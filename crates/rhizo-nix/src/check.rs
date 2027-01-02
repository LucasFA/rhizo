//! The type checker. Types flow down into literals and functions where they
//! are known, and up from everything else. What has no known type is `Any`,
//! which agrees with everything, so untyped code passes.

use crate::ast::*;
use crate::nixos;
use crate::parse::File;
use crate::prelude::{Prelude, is_scope};
use crate::types::{Comment, Field, Import, PRIMITIVES, Record, Type, is_name, parse_comment};
use crate::{Error, Span};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::rc::Rc;

/// Something wrong in a file.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Diagnostic {
    pub start: u32,
    pub end: u32,
    /// Stable, for programs.
    pub code: &'static str,
    pub message: String,
    /// What to write there instead, if that is clear.
    pub fix: Option<String>,
    /// It may be right. What isn't a hint is an error: Nix fails if it gets
    /// there, or the types that the file declares don't allow it.
    pub hint: bool,
}

type Vars = BTreeMap<Name, Type>;

/// What names mean at some place: a list of scopes, innermost first.
#[derive(Clone, Default)]
struct Env(Option<Rc<Scope>>);

struct Scope {
    kind: ScopeKind,
    up: Env,
}

enum ScopeKind {
    Vars(Vars),
    With(Type),
    /// What a condition says about a variable (`x`) or an attribute (`x.a`).
    Fact(String, Type),
}

impl Env {
    fn with(&self, kind: ScopeKind) -> Env {
        Env(Some(Rc::new(Scope { kind, up: self.clone() })))
    }

    fn facts(&self, facts: Vec<(String, Type)>) -> Env {
        facts.into_iter().fold(self.clone(), |env, (k, t)| env.with(ScopeKind::Fact(k, t)))
    }

    fn scopes(&self) -> impl Iterator<Item = &ScopeKind> {
        std::iter::successors(self.0.as_deref(), |s| s.up.0.as_deref()).map(|s| &s.kind)
    }

    /// What is known about `x.a`, where `root` is `x`.
    fn fact(&self, key: &str, root: &str) -> Option<Type> {
        for scope in self.scopes() {
            match scope {
                ScopeKind::Fact(k, t) if k == key => return Some(t.clone()),
                ScopeKind::Vars(vars) if vars.contains_key(root) => return None,
                _ => {}
            }
        }
        None
    }
}

enum Todo<'a> {
    Expr(&'a Expr, Env),
    /// An attribute of another type.
    Attr(Type, Name, Span),
    /// The set that a function for `Fix` gets: what the body gives, on top of
    /// the attributes that are allowed.
    Final(Rc<Type>, &'a Expr, Env),
}

enum Lazy<'a> {
    /// `true` if it has to be looked at even if nothing needs it.
    Todo(Todo<'a>, bool),
    Busy,
    Done(Type),
}

/// Checks files that can import each other.
pub struct Session {
    prelude: Rc<Prelude>,
    /// `None` while a file is looked at.
    modules: RefCell<BTreeMap<PathBuf, Option<Rc<Exports>>>>,
}

/// What a file gives to files that import it.
#[derive(Default)]
struct Exports {
    ty: Option<Type>,
    /// The types it names, by the name that they have everywhere.
    names: BTreeMap<Name, Name>,
    /// Those types, and those that they use.
    aliases: BTreeMap<Name, Type>,
}

struct Checker<'a> {
    file: &'a File,
    session: &'a Session,
    prelude: &'a Prelude,
    path: Option<&'a Path>,
    /// Of packages that were looked at.
    packages: BTreeMap<Name, Type>,
    /// The types this file can use, and how they are called in `aliases`.
    names: BTreeMap<Name, Name>,
    aliases: BTreeMap<Name, Type>,
    comments: Vec<Comment>,
    lazies: Vec<Lazy<'a>>,
    out: BTreeSet<Diagnostic>,
    /// The function in `f a // { default = b; }`, whose `default` isn't used.
    replaced: Option<Span>,
    /// Types of arguments that Nix takes other values for as well.
    loose: Vec<Type>,
    /// Has type comments. Without them, only what is wrong in every case is an
    /// error, not what may be null or missing, and any `with` is allowed.
    typed: bool,
    probe: Option<Probe>,
}

/// What is known about a place in a file.
#[derive(Debug, Default)]
pub struct Probe {
    at: u32,
    /// The type of the name that is there, and where that is.
    pub found: Option<(crate::Span, Type)>,
    /// All names that could be there.
    pub names: BTreeMap<Name, Type>,
}

impl Session {
    pub fn new(prelude: impl Into<Rc<Prelude>>) -> Session {
        Session { prelude: prelude.into(), modules: RefCell::default() }
    }

    /// Checks a file. `path` is where it is, to find others from it.
    /// `expected` is the type it should have, if it isn't enough that it is
    /// right by itself. An error is about `expected`.
    pub fn check(
        &self,
        file: &File,
        src: &str,
        path: Option<&Path>,
        expected: Option<&str>,
    ) -> Result<Vec<Diagnostic>, String> {
        Ok(self.run(file, src, path, expected, None)?.0)
    }

    /// What is known at a byte of a file, for editors. The rest is as for
    /// [`check`](Self::check).
    pub fn probe(
        &self,
        file: &File,
        src: &str,
        path: Option<&Path>,
        expected: Option<&str>,
        at: u32,
    ) -> Result<Probe, String> {
        let probe = Probe { at, ..Probe::default() };
        Ok(self.run(file, src, path, expected, Some(probe))?.1.unwrap_or_default())
    }

    fn run(
        &self,
        file: &File,
        src: &str,
        path: Option<&Path>,
        expected: Option<&str>,
        probe: Option<Probe>,
    ) -> Result<(Vec<Diagnostic>, Option<Probe>), String> {
        let expected = expected.map(|t| self.prelude.parse(t)).transpose()?;
        let mut c = self.checker(file, src, path);
        c.probe = probe;
        let env = c.globals();
        match expected {
            Some(t) => c.check(&file.root, &t, &env),
            None => drop(c.infer(&file.root, &env)),
        }
        let mut i = 0;
        while i < c.lazies.len() {
            if matches!(c.lazies[i], Lazy::Todo(_, true)) {
                c.force(i);
            }
            i += 1;
        }
        Ok((c.out.into_iter().collect(), c.probe))
    }

    fn checker<'a>(&'a self, file: &'a File, src: &str, path: Option<&'a Path>) -> Checker<'a> {
        let mut c = Checker {
            file,
            session: self,
            prelude: &self.prelude,
            path,
            packages: BTreeMap::new(),
            names: self.prelude.aliases.keys().map(|n| (n.clone(), n.clone())).collect(),
            aliases: self.prelude.aliases.clone(),
            comments: Vec::new(),
            lazies: Vec::new(),
            out: BTreeSet::new(),
            replaced: None,
            loose: Vec::new(),
            typed: !file.comments.is_empty(),
            probe: None,
        };
        c.read_comments(src);
        c
    }

    /// Looks at a file that another one imports. Errors in it are not
    /// reported, since they are its own.
    fn module(&self, path: &Path) -> Result<Rc<Exports>, String> {
        let shown = path.display();
        let mut path = path.canonicalize().map_err(|_| format!("there is no {shown}"))?;
        if path.is_dir() {
            path.push("default.nix");
        }
        if let Some(known) = self.modules.borrow().get(&path) {
            // A file that imports itself has some type, but which?
            return Ok(known.clone().unwrap_or_default());
        }
        let src = std::fs::read_to_string(&path).map_err(|e| format!("{shown}: {e}"))?;
        let file = crate::parse(&src).map_err(|e| {
            let (line, column) = crate::position(&src, e.span.start);
            format!("{shown}:{line}:{column}: {}", e.message)
        })?;
        self.modules.borrow_mut().insert(path.clone(), None);
        let exports = {
            let mut c = self.checker(&file, &src, Some(&path));
            let declared = match &file.root.kind {
                Kind::Typed(i, _) => c.annotation(Some(*i)),
                _ => None,
            };
            let ty = declared.unwrap_or_else(|| {
                let env = c.globals();
                let t = c.infer(&file.root, &env);
                c.freeze(&t, 8)
            });
            let known = &self.prelude.aliases;
            c.names.retain(|n, _| !known.contains_key(n));
            c.aliases.retain(|n, _| !known.contains_key(n));
            Rc::new(Exports { ty: Some(ty), names: c.names, aliases: c.aliases })
        };
        self.modules.borrow_mut().insert(path, Some(exports.clone()));
        Ok(exports)
    }
}

/// `x` or `x.a.b`, with its first name.
fn key(e: &Expr) -> Option<(String, &str)> {
    match &e.kind {
        Kind::Var(x) => Some((x.to_string(), x)),
        Kind::Select(from, path, None) => {
            let (mut k, root) = key(from)?;
            for name in path {
                let AttrNameKind::Static(name) = &name.kind else { return None };
                k.push('.');
                k.push_str(name);
            }
            Some((k, root))
        }
        _ => None,
    }
}

/// The last name of what is called: `optional` in `lib.optional x y`.
fn last_name(e: &Expr) -> Option<&str> {
    match &e.kind {
        Kind::Var(x) => Some(x),
        Kind::Select(_, path, None) => match &path.last()?.kind {
            AttrNameKind::Static(name) => Some(name),
            AttrNameKind::Dynamic(_) => None,
        },
        _ => None,
    }
}

/// The name that was probably meant with a misspelt one.
#[derive(Default)]
struct Meant {
    /// The misspelt one has this many bytes.
    len: usize,
    name: Option<Name>,
    /// Others are as close.
    unclear: bool,
}

/// For the end of a message.
impl fmt::Display for Meant {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        self.name.iter().try_for_each(|n| write!(f, "; did you mean '{n}'?"))
    }
}

/// How many letters to add, remove, change or swap.
fn distance(a: &str, b: &str) -> usize {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let mut rows = vec![(0..=b.len()).collect::<Vec<_>>()];
    for i in 1..=a.len() {
        let mut row = vec![i];
        for j in 1..=b.len() {
            let change = rows[i - 1][j - 1] + usize::from(a[i - 1] != b[j - 1]);
            let mut n = change.min(rows[i - 1][j] + 1).min(row[j - 1] + 1);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                n = n.min(rows[i - 2][j - 2] + 1);
            }
            row.push(n);
        }
        rows.push(row);
    }
    rows[a.len()][b.len()]
}

/// Whether a name is so close to another that it is probably that one. Names
/// like `src2` and `qmakeFlags` (for `cmakeFlags`) are not.
fn slip(name: &str, meant: &str) -> bool {
    let sorted = |s: &str| {
        let mut letters: Vec<_> = s.chars().collect();
        letters.sort_unstable();
        letters
    };
    let digit = |s: &str| s.contains(|c: char| c.is_ascii_digit());
    // Among short names, only swapped letters: there are `tag` and `tags`.
    (name.len() >= 5 || sorted(name) == sorted(meant))
        && name.chars().next() == meant.chars().next()
        && digit(name) == digit(meant)
        && distance(name, meant) == 1
}

fn did_you_mean<'n>(name: &str, names: impl Iterator<Item = &'n Name>) -> Meant {
    let limit = (name.len() / 4).clamp(1, 3);
    let mut best: Option<(usize, &Name)> = None;
    let mut unclear = false;
    for n in names.filter(|n| n.len().abs_diff(name.len()) <= limit) {
        let new = (distance(name, n), n);
        if new.0 <= limit && best.is_none_or(|best| new <= best) {
            unclear = best.is_some_and(|best| best.0 == new.0 && (unclear || best.1 != n));
            best = Some(new);
        } else {
            unclear |= best.is_some_and(|best| best.0 == new.0 && best.1 != n);
        }
    }
    Meant { len: name.len(), name: best.map(|(_, n)| n.clone()), unclear }
}

/// Which types `isString` and others are true for.
fn predicate(name: &str) -> Option<fn(&Type) -> bool> {
    Some(match name {
        "isNull" => |t| *t == Type::Null,
        "isString" => |t| matches!(t, Type::Str | Type::Text(_)),
        "isInt" => |t| *t == Type::Int,
        "isBool" => |t| *t == Type::Bool,
        "isFloat" => |t| *t == Type::Float,
        "isPath" => |t| *t == Type::Path,
        "isList" => |t| matches!(t, Type::List(_)),
        "isFunction" => |t| matches!(t, Type::Fun(_)),
        "isAttrs" => |t| matches!(t, Type::Record(_) | Type::Named(_) | Type::Package(_)),
        _ => return None,
    })
}

impl<'a> Checker<'a> {
    fn error(&mut self, span: Span, code: &'static str, message: impl Into<String>) {
        let (start, end) = (span.start, span.end);
        self.out.insert(Diagnostic { start, end, code, message: message.into(), fix: None, hint: false });
    }

    fn hint(&mut self, span: Span, code: &'static str, message: impl Into<String>) {
        let (start, end) = (span.start, span.end);
        self.out.insert(Diagnostic { start, end, code, message: message.into(), fix: None, hint: true });
    }

    /// An error about a name that may be misspelt.
    fn misspelt(&mut self, span: Span, code: &'static str, message: String, meant: Meant) {
        let (start, end) = (span.start, span.end);
        // It may be written as `"name"`, or be a part of `a.b = …`.
        let whole = (end - start) as usize == meant.len;
        let fix = meant.name.filter(|n| whole && !meant.unclear && meant.len > 2 && is_name(n));
        // Any name is allowed where one only looks wrong.
        let hint = code == "type.misspelt";
        self.out.insert(Diagnostic { start, end, code, message, fix: fix.map(|n| n.to_string()), hint });
    }

    fn globals(&self) -> Env {
        Env::default().with(ScopeKind::Vars(self.prelude.globals.clone()))
    }

    /// Where a path in this file leads, if it is known where this file is.
    fn find(&self, path: &str) -> Option<PathBuf> {
        let relative = path.starts_with("./") || path.starts_with("../");
        relative.then_some(self.path?.parent()?.join(path))
    }

    /// Whether there are files whose names start with this path, as `./fix-`
    /// in `./fix- + v`.
    fn starts_a_name(&self, path: &str) -> bool {
        let Some(path) = self.find(path) else { return false };
        let (Some(dir), Some(start)) = (path.parent(), path.file_name()) else { return false };
        let start = start.as_encoded_bytes();
        let mut files = std::fs::read_dir(dir).into_iter().flatten().flatten();
        files.any(|f| f.file_name().as_encoded_bytes().starts_with(start))
    }

    /// The type of an imported file.
    fn import(&mut self, path: &str, span: Span) -> Type {
        let Some(path) = self.find(path) else { return Type::Any };
        if !path.exists() {
            self.no_file(span, &path.display().to_string());
            return Type::Any;
        }
        match self.session.module(&path) {
            Ok(m) => {
                self.aliases.extend(m.aliases.iter().map(|(n, t)| (n.clone(), t.clone())));
                m.ty.clone().unwrap_or(Type::Any)
            }
            Err(message) => {
                self.error(span, "type.import", message);
                Type::Any
            }
        }
    }

    /// A hint, since files can be put there later, or this one elsewhere.
    fn no_file(&mut self, span: Span, path: &str) {
        self.hint(span, "type.no-file", format!("there is no {path}"));
    }

    /// A type that doesn't need this checker. What is deeper than `depth` or
    /// contains itself becomes `Any`.
    fn freeze(&mut self, t: &Type, depth: usize) -> Type {
        let t = self.resolve(t);
        if depth == 0 {
            return Type::Any;
        }
        match &t {
            Type::List(t) => Type::list(self.freeze(t, depth - 1)),
            Type::Fix(t) => Type::Fix(Rc::new(self.freeze(t, depth - 1))),
            Type::Fun(f) => Type::fun(self.freeze(&f.0, depth - 1), self.freeze(&f.1, depth - 1)),
            Type::Union(parts) => {
                Type::union(parts.iter().map(|t| self.freeze(t, depth - 1)).collect::<Vec<_>>())
            }
            Type::Record(r) => {
                let mut r = (**r).clone();
                r.fields.values_mut().for_each(|f| f.ty = self.freeze(&f.ty, depth - 1));
                r.rest = r.rest.map(|t| self.freeze(&t, depth - 1));
                Type::record(r)
            }
            _ => t,
        }
    }

    fn read_comments(&mut self, src: &str) {
        for (i, span) in self.file.comments.iter().enumerate() {
            let comment = parse_comment(src, *span).unwrap_or_else(|Error { span, message }| {
                self.error(span, "type.syntax", message);
                Comment { ty: Some(Type::Any), ..Comment::default() }
            });
            if comment.ty.is_some() && self.file.loose.contains(&i) {
                let message = "this type is not above anything it can describe: a binding, an argument, or an \
                               expression that is not part of an operation or list";
                self.error(*span, "type.loose", message);
            }
            self.comments.push(comment);
        }
        let mut comments = std::mem::take(&mut self.comments);

        // A file's own types may have the names of those in `nixpkgs.types`.
        let mut own: BTreeMap<Name, Name> = BTreeMap::new();
        for Import { names, path, span: at } in comments.iter().flat_map(|c| &c.imports) {
            let module = match self.find(path).map(|p| self.session.module(&p)) {
                Some(Ok(module)) => module,
                Some(Err(message)) => {
                    self.error(*at, "type.import", message);
                    Rc::default()
                }
                None => Rc::default(),
            };
            self.aliases.extend(module.aliases.iter().map(|(n, t)| (n.clone(), t.clone())));
            for (name, span) in names {
                let known = module.names.get(name).cloned();
                if known.is_none() && module.ty.is_some() {
                    let hint = did_you_mean(name, module.names.keys());
                    let message = format!("{path} has no type {name}{hint}");
                    self.misspelt(*span, "type.unknown-type", message, hint);
                }
                let known = known.unwrap_or_else(|| {
                    self.aliases.insert(name.clone(), Type::Any);
                    name.clone()
                });
                if own.insert(name.clone(), known).is_some() {
                    self.error(*span, "type.duplicate", format!("there is already a type {name}"));
                }
            }
        }
        let path = self.path.map(|p| p.display().to_string()).unwrap_or_default();
        for comment in &mut comments {
            comment.aliases.retain(|(name, span, _)| {
                let new = !own.contains_key(name);
                if new {
                    own.insert(name.clone(), format!("{name}\0{path}").into());
                } else {
                    self.error(*span, "type.duplicate", format!("there is already a type {name}"));
                }
                new
            });
        }
        self.names.extend(own);

        for (name, span) in comments.iter().flat_map(|c| &c.uses) {
            if !self.names.contains_key(name) {
                let known = PRIMITIVES.map(Name::from);
                let hint = did_you_mean(name, self.names.keys().chain(&known));
                let message = format!("there is no type {name}{hint}");
                self.misspelt(*span, "type.unknown-type", message, hint);
                self.names.insert(name.clone(), name.clone());
                self.aliases.insert(name.clone(), Type::Any);
            }
        }
        let mut rename = |t: &Type| match t {
            Type::Named(n) => Some(Type::Named(self.names[n].clone())),
            _ => None,
        };
        for comment in &mut comments {
            for (name, _, ty) in &mut comment.aliases {
                *ty = ty.map(&mut rename);
                self.aliases.insert(self.names[name].clone(), ty.clone());
            }
            comment.ty = comment.ty.as_ref().map(|t| t.map(&mut rename));
        }
        // Now that all names are known, `&` can be worked out.
        for (comment, span) in comments.iter_mut().zip(&self.file.comments) {
            for (name, _, ty) in &comment.aliases {
                let t = self.settle(ty, *span);
                self.aliases.insert(self.names[name].clone(), t);
            }
            comment.ty = comment.ty.as_ref().map(|t| self.settle(t, *span));
        }
        self.comments = comments;
    }

    fn settle(&mut self, t: &Type, span: Span) -> Type {
        t.settle(&self.aliases).unwrap_or_else(|t| {
            self.error(span, "type.syntax", format!("`&` needs two sets, and {t} is not one"));
            Type::Any
        })
    }

    /// The type in a comment. `None` if it only names types.
    fn annotation(&self, comment: Option<usize>) -> Option<Type> {
        self.comments[comment?].ty.clone()
    }

    fn force(&mut self, i: usize) -> Type {
        let todo = match std::mem::replace(&mut self.lazies[i], Lazy::Busy) {
            // It depends on itself, which is fine in Nix if it isn't strict.
            Lazy::Busy => return Type::Any,
            Lazy::Done(t) => {
                self.lazies[i] = Lazy::Done(t.clone());
                return t;
            }
            Lazy::Todo(todo, _) => todo,
        };
        let ty = match todo {
            Todo::Expr(e, env) => self.infer(e, &env),
            Todo::Attr(from, name, span) => self.attr(&from, &name, span),
            Todo::Final(base, body, env) => {
                let body = self.infer(body, &env);
                match (self.as_record(&base), self.as_record(&body)) {
                    (Some(base), Some(body)) => {
                        let (mut base, mut body) = ((*base).clone(), (*body).clone());
                        // Builders add attributes to sets such as `passthru`.
                        for (name, f) in &mut body.fields {
                            let Some(Field { ty: added @ Type::Record(_), .. }) = base.fields.get(name)
                            else {
                                continue;
                            };
                            if let (Some(added), Some(own)) = (self.as_record(added), self.as_record(&f.ty)) {
                                let mut added = (*added).clone();
                                added.fields.values_mut().for_each(|f| f.optional = false);
                                let rest = own.rest.clone();
                                f.ty = Type::record(Record { rest, ..self.merge(&added, &own) });
                            }
                        }
                        // What the body doesn't set may be missing.
                        base.fields.values_mut().for_each(|f| f.optional = true);
                        base.fields.insert("finalPackage".into(), Field::required(Type::Named("Drv".into())));
                        base.fields.insert("overrideAttrs".into(), Field::required(Type::Any));
                        let rest = body.rest.clone();
                        Type::record(Record { rest, ..self.merge(&base, &body) })
                    }
                    _ => Type::Any,
                }
            }
        };
        let ty = self.resolve(&ty);
        self.lazies[i] = Lazy::Done(ty.clone());
        ty
    }

    fn resolve(&mut self, t: &Type) -> Type {
        match t {
            Type::Lazy(i) => self.force(*i),
            Type::Union(parts) if parts.iter().any(|p| matches!(p, Type::Lazy(_))) => {
                let parts: Vec<_> = parts.iter().map(|p| self.resolve(p)).collect();
                Type::union(parts)
            }
            t => t.clone(),
        }
    }

    /// The type behind names.
    fn expand(&mut self, t: &Type) -> Type {
        let mut t = self.resolve(t);
        for _ in 0..20 {
            match &t {
                Type::Named(n) => match self.aliases.get(n).cloned() {
                    Some(next) => t = self.resolve(&next),
                    None => {
                        if let Some(set) = self.packages.get(n) {
                            return set.clone();
                        }
                        let Some(set) = self.prelude.set(n) else { return t };
                        return self.packages.entry(n.clone()).or_insert(Type::record(set)).clone();
                    }
                },
                Type::Package(n) => {
                    let new = || Type::record(self.prelude.package(n));
                    return self.packages.entry(n.clone()).or_insert_with(new).clone();
                }
                Type::Union(parts)
                    if parts.iter().any(|p| matches!(p, Type::Named(_) | Type::Package(_))) =>
                {
                    let parts: Vec<_> = parts.iter().map(|p| self.expand(p)).collect();
                    return Type::union(parts);
                }
                _ => return t,
            }
        }
        Type::Any
    }

    /// What `callPackage` gives to a file of this type, such as `Package`.
    fn scope_of(&self, name: &Name) -> Option<Type> {
        match self.prelude.aliases.get(name)? {
            Type::Fun(f) if matches!(&f.0, Type::Named(n) if is_scope(n)) => Some(f.0.clone()),
            _ => None,
        }
    }

    /// One record for a set, or for one of several: then attributes that not
    /// all have are optional.
    fn as_record(&mut self, t: &Type) -> Option<Rc<Record>> {
        let t = self.expand(t);
        if let Type::Record(r) = &t {
            return Some(r.clone());
        }
        let mut out: Option<Record> = None;
        for part in t.parts() {
            let Type::Record(r) = part else { return None };
            let Some(old) = &mut out else {
                out = Some((**r).clone());
                continue;
            };
            for (name, field) in &mut old.fields {
                match r.fields.get(name) {
                    Some(f) => {
                        let types = [self.resolve(&field.ty), self.resolve(&f.ty)];
                        *field = Field { ty: Type::union(types), optional: field.optional || f.optional };
                    }
                    None => field.optional = true,
                }
            }
            for (name, f) in &r.fields {
                let new = || Field { ty: f.ty.clone(), optional: true };
                old.fields.entry(name.clone()).or_insert_with(new);
            }
            old.rest = match (old.rest.take(), r.rest.clone()) {
                (Some(a), Some(b)) => Some(Type::union([a, b])),
                (a, b) => a.or(b),
            };
        }
        out.map(Rc::new)
    }

    /// `a // b`
    fn merge(&mut self, a: &Record, b: &Record) -> Record {
        let mut out = a.clone();
        if let Some(rest) = &b.rest {
            for (name, f) in &mut out.fields {
                if !b.fields.contains_key(name) {
                    f.ty = Type::union([self.resolve(&f.ty), rest.clone()]);
                }
            }
            out.rest = Some(match out.rest {
                Some(old) => Type::union([old, rest.clone()]),
                None => rest.clone(),
            });
        }
        for (name, f) in &b.fields {
            let new = match (f.optional, a.fields.get(name)) {
                (true, Some(old)) => {
                    let types = [self.resolve(&old.ty), self.resolve(&f.ty)];
                    Field { ty: Type::union(types), optional: old.optional }
                }
                _ => f.clone(),
            };
            out.fields.insert(name.clone(), new);
        }
        out
    }

    /// Whether a value of type `s` can be used as `t`, and if not, why.
    fn assignable(&mut self, s: &Type, t: &Type, depth: usize) -> Result<(), String> {
        if s == t || depth > 30 {
            return Ok(());
        }
        let (s, t) = (self.resolve(s), self.resolve(t));
        match (&s, &t) {
            (Type::Any | Type::Never, _) | (_, Type::Any) => return Ok(()),
            (Type::Named(a), Type::Named(b)) if a == b => return Ok(()),
            // What fits one package fits all.
            (Type::Package(_), Type::Package(_)) => return Ok(()),
            (Type::Package(_), Type::Named(n)) if &**n == "Drv" => return Ok(()),
            (Type::Named(n), Type::Package(_)) if &**n == "Drv" => return Ok(()),
            // callPackage only gives what a function asks for.
            (Type::Fun(f), Type::Named(n)) if self.scope_of(n).is_some() => {
                let scope = self.scope_of(n).expect("it has one");
                let nixpkgs = self.as_record(&scope);
                let (Some(params), Some(nixpkgs)) = (self.as_record(&f.0), nixpkgs) else { return Ok(()) };
                let missing = |(n, p): &(&Name, &Field)| {
                    !p.optional && !nixpkgs.fields.contains_key(*n) && nixpkgs.rest.is_none()
                };
                return match params.fields.iter().find(missing) {
                    Some((name, _)) => Err(format!("it needs '{name}', which nixpkgs doesn't have")),
                    None => Ok(()),
                };
            }
            (Type::Union(parts), _) => {
                let mut wrong = Ok(());
                for p in parts.iter() {
                    match self.assignable(p, &t, depth + 1) {
                        Ok(()) if !self.typed => return Ok(()),
                        Ok(()) => {}
                        Err(e) if self.typed => return Err(e),
                        Err(e) => wrong = wrong.and(Err(e)),
                    }
                }
                return wrong;
            }
            (_, Type::Union(parts)) => {
                let mut reason = None;
                for p in parts.iter() {
                    match self.assignable(&s, p, depth + 1) {
                        Ok(()) => return Ok(()),
                        // Of a set, say what is wrong with it as a set.
                        Err(r) if r.starts_with("attribute") || r.starts_with("in attribute") => {
                            reason = Some(r)
                        }
                        Err(_) => {}
                    }
                }
                return Err(reason.unwrap_or_else(|| self.mismatch(&s, &t)));
            }
            _ => {}
        }
        let (se, te) = (self.expand(&s), self.expand(&t));
        if matches!(se, Type::Union(_)) || matches!(te, Type::Union(_)) {
            return self.assignable(&se, &te, depth + 1);
        }
        let ok = match (&se, &te) {
            (Type::Any, _) | (_, Type::Any) => true,
            (Type::Text(_), Type::Str) | (Type::Int, Type::Float) => true,
            // Nobody knows which string it is.
            (Type::Str, Type::Text(_)) if !self.typed => true,
            (Type::List(a), Type::List(b)) => return self.assignable(a, b, depth + 1),
            (Type::Fun(a), Type::Fun(b)) => {
                let any = |_: &Name| Type::Any;
                let (a0, a1, b0, b1) =
                    (a.0.replace(&any), a.1.replace(&any), b.0.replace(&any), b.1.replace(&any));
                return self
                    .assignable(&b0, &a0, depth + 1)
                    .and_then(|()| self.assignable(&a1, &b1, depth + 1))
                    .map_err(|_| self.mismatch(&s, &t));
            }
            (Type::Fun(f), Type::Fix(t)) => return self.assignable(&f.1, t, depth + 1),
            (_, Type::Fix(t)) => return self.assignable(&s, t, depth + 1),
            (Type::Record(r), Type::Fun(_)) => r.rest.is_some() || r.fields.contains_key("__functor"),
            (Type::Record(a), Type::Record(b)) => return self.record_assignable(a, b, depth),
            (Type::Var(_), _) | (_, Type::Var(_)) => true,
            (a, b) => a == b,
        };
        if ok { Ok(()) } else { Err(self.mismatch(&s, &t)) }
    }

    fn mismatch(&self, s: &Type, t: &Type) -> String {
        format!("expected {t}, found {s}")
    }

    fn record_assignable(&mut self, a: &Record, b: &Record, depth: usize) -> Result<(), String> {
        for (name, want) in &b.fields {
            let have = match a.fields.get(name) {
                Some(f) if f.optional && !want.optional => {
                    return Err(format!("attribute '{name}' may be missing"));
                }
                Some(f) => f.ty.clone(),
                None => match &a.rest {
                    // It may have that attribute, but nobody knows.
                    Some(_) if want.optional && !self.typed => continue,
                    Some(rest) => rest.clone(),
                    None if want.optional => continue,
                    None => return Err(format!("attribute '{name}' is missing")),
                },
            };
            self.assignable(&have, &want.ty, depth + 1).map_err(|e| inside(name, &e))?;
        }
        for (name, f) in a.fields.iter().filter(|(n, _)| !b.fields.contains_key(*n)) {
            match &b.rest {
                Some(rest) => self.assignable(&f.ty, rest, depth + 1).map_err(|e| inside(name, &e))?,
                None => {
                    let hint = did_you_mean(name, b.fields.keys());
                    return Err(format!("attribute '{name}' is not expected{hint}"));
                }
            }
        }
        Ok(())
    }

    fn expect(&mut self, span: Span, found: &Type, expected: &Type) {
        let Err(message) = self.assignable(found, expected, 0) else { return };
        let any = Type::Named("DrvEnv".into());
        if self.loose.contains(expected) && self.assignable(found, &any, 0).is_ok() {
            self.hint(span, "type.mismatch", message);
        } else {
            self.error(span, "type.mismatch", message);
        }
    }

    /// Notes that values of other types than `t` work too, if a derivation can
    /// have them: `dontStrip = 1`, or a list of strings for a string.
    fn loosen(&mut self, t: &Type) {
        let t = self.resolve(t);
        for part in self.expand(&t).parts() {
            if let Type::List(item) = part {
                let item = self.resolve(item);
                self.loose.push(item);
            }
        }
        self.loose.push(t);
    }

    /// Checks that `${…}` or `toString` can make a string of it.
    fn coerce(&mut self, e: &'a Expr, env: &Env) {
        let t = self.infer(e, env);
        self.coercible(e.span, &t);
    }

    fn coercible(&mut self, span: Span, t: &Type) {
        let expanded = self.expand(t);
        let mut bad = None;
        for part in expanded.parts() {
            let ok = match part {
                Type::Any | Type::Never | Type::Str | Type::Text(_) | Type::Path | Type::Var(_) => true,
                Type::Record(r) => {
                    r.rest.is_some() || ["outPath", "__toString"].iter().any(|n| r.fields.contains_key(*n))
                }
                _ => false,
            };
            if !ok {
                bad = Some(part);
            } else if !self.typed {
                return;
            }
        }
        if let Some(part) = bad {
            let hint = match part {
                Type::Int | Type::Float => "; use `toString`",
                Type::Null if *t != Type::Null => "; it may be null",
                _ => "",
            };
            self.error(span, "type.not-a-string", format!("{t} can't be put in a string{hint}"));
        }
    }

    fn lookup(&mut self, name: &Name, span: Span, env: &Env) -> Type {
        let ty = self.variable(name, span, env);
        if self.is_probed(span) {
            for scope in env.scopes() {
                match scope {
                    ScopeKind::Vars(vars) => self.could_be(vars),
                    ScopeKind::With(t) => self.could_have(t),
                    ScopeKind::Fact(..) => {}
                }
            }
            self.probed(span, &ty);
        }
        ty
    }

    fn is_probed(&self, span: Span) -> bool {
        self.probe.as_ref().is_some_and(|p| span.start <= p.at && p.at <= span.end)
    }

    /// Notes the type of the name at `span`, if somebody asks.
    fn probed(&mut self, span: Span, ty: &Type) {
        if self.is_probed(span) {
            let ty = self.resolve(ty);
            let probe = self.probe.as_mut().expect("just seen");
            // It may be looked at more than once, with more or less known.
            if ty != Type::Any || probe.found.is_none() {
                probe.found = Some((span, ty));
            }
        }
    }

    fn could_be<'n>(&mut self, names: impl IntoIterator<Item = (&'n Name, &'n Type)>) {
        for (name, ty) in names {
            let ty = self.resolve(ty);
            if let Some(probe) = &mut self.probe {
                probe.names.entry(name.clone()).or_insert(ty);
            }
        }
    }

    fn could_have(&mut self, set: &Type) {
        for part in self.expand(set).parts() {
            if let Type::Record(r) = part {
                self.could_be(r.fields.iter().map(|(n, f)| (n, &f.ty)));
            }
        }
    }

    fn variable(&mut self, name: &Name, span: Span, env: &Env) -> Type {
        let mut withs = Vec::new();
        for scope in env.scopes() {
            match scope {
                ScopeKind::Fact(k, t) if **k == **name => return t.clone(),
                ScopeKind::Vars(vars) => {
                    if let Some(t) = vars.get(name) {
                        return self.resolve(t);
                    }
                }
                ScopeKind::With(t) => withs.push(t.clone()),
                ScopeKind::Fact(..) => {}
            }
        }
        for t in &withs {
            let Some(r) = self.as_record(t) else { return Type::Any };
            if let Some(f) = r.fields.get(name) {
                return self.resolve(&f.ty);
            }
            if r.rest.is_some() {
                return Type::Any;
            }
        }
        let mut names: Vec<Name> = Vec::new();
        for scope in env.scopes() {
            if let ScopeKind::Vars(vars) = scope {
                names.extend(vars.keys().cloned());
            }
        }
        for t in &withs {
            names.extend(self.as_record(t).iter().flat_map(|r| r.fields.keys().cloned()));
        }
        let mut hint = did_you_mean(name, names.iter());
        // In `{ cmaek }: [ cmake ]`, the argument is wrong.
        if let Some(pkgs) = self.as_record(&Type::Named("Nixpkgs".into())) {
            let is_package = |n: &Name| pkgs.fields.contains_key(n);
            hint.unclear |= is_package(name) && !hint.name.as_ref().is_some_and(is_package);
        }
        self.misspelt(span, "type.undefined", format!("undefined variable '{name}'{hint}"), hint);
        Type::Any
    }

    /// `from.name`
    fn attr(&mut self, from: &Type, name: &Name, span: Span) -> Type {
        self.attr_or(from, name, span, false).0
    }

    /// The type of an attribute, and whether it can be missing, which is an
    /// error unless it `may_miss`.
    fn attr_or(&mut self, from: &Type, name: &Name, span: Span, may_miss: bool) -> (Type, bool) {
        let found = self.find_attr(from, name, span, may_miss);
        if self.is_probed(span) {
            self.could_have(from);
            self.probed(span, &found.0);
        }
        found
    }

    fn find_attr(&mut self, from: &Type, name: &Name, span: Span, may_miss: bool) -> (Type, bool) {
        let shown = self.resolve(from);
        let from = self.expand(from);
        let mut found = Vec::new();
        let mut missing = false;
        // Held back until it is known whether another part has it.
        let mut errors = Vec::new();
        for part in from.parts() {
            let r = match part {
                Type::Any | Type::Never | Type::Var(_) => {
                    found.push(Type::Any);
                    continue;
                }
                Type::Record(r) => r,
                // What `callPackage` adds to functions.
                Type::Fun(_) if name.starts_with("override") => {
                    found.push(Type::Any);
                    continue;
                }
                _ if may_miss => {
                    missing = true;
                    continue;
                }
                _ => {
                    let what = if from.parts().len() > 1 {
                        format!("{shown} may be {part}")
                    } else {
                        shown.to_string()
                    };
                    errors.push((format!("{what}, which has no attribute '{name}'"), Meant::default()));
                    continue;
                }
            };
            match (r.fields.get(name), &r.rest) {
                (Some(f), _) => {
                    if f.optional {
                        if !may_miss && self.typed {
                            let message =
                                format!("attribute '{name}' may be missing; use `or` or check with `?`");
                            self.error(span, "type.may-be-missing", message);
                        }
                        missing = true;
                    }
                    found.push(self.resolve(&f.ty));
                }
                (None, Some(rest)) => {
                    // Allowed, but more likely a mistake.
                    if let Some(n) = r.fields.keys().filter(|n| !may_miss && slip(name, n)).min() {
                        let message = format!("'{name}' looks like a misspelt '{n}'");
                        let meant = Meant { len: name.len(), name: Some(n.clone()), unclear: false };
                        self.misspelt(span, "type.misspelt", message, meant);
                    }
                    missing = true;
                    found.push(rest.clone());
                }
                (None, None) if may_miss => missing = true,
                (None, None) => {
                    let hint = did_you_mean(name, r.fields.keys());
                    let set = match &shown {
                        t @ (Type::Named(_) | Type::Package(_)) => format!("{t} has"),
                        _ => "this set has".into(),
                    };
                    errors.push((format!("{set} no attribute '{name}'{hint}"), hint));
                }
            }
        }
        if self.typed || found.is_empty() {
            for (message, hint) in errors {
                self.misspelt(span, "type.no-attribute", message, hint);
            }
        }
        if found.is_empty() && !missing {
            found.push(Type::Any); // There was an error.
        }
        (Type::union(found), missing)
    }

    fn select(&mut self, from: &'a Expr, path: &'a [AttrName], default: Option<&'a Expr>, env: &Env) -> Type {
        // Of the longest prefix that a condition says something about.
        let mut known = None;
        if let Some((mut k, root)) = key(from) {
            for (i, name) in path.iter().enumerate() {
                let AttrNameKind::Static(name) = &name.kind else { break };
                k.push('.');
                k.push_str(name);
                if let Some(t) = env.fact(&k, root) {
                    known = Some((i + 1, t));
                }
            }
        }
        let (skip, mut t) = known.unwrap_or_else(|| (0, self.infer(from, env)));
        let mut missing = false;
        for name in &path[skip..] {
            let known = match &name.kind {
                AttrNameKind::Static(name) => Some(name.clone()),
                AttrNameKind::Dynamic(e) => {
                    self.coerce(e, env);
                    match self.infer(e, env) {
                        Type::Text(name) => Some(name),
                        _ => None,
                    }
                }
            };
            let Some(attr) = known else {
                // Any of them.
                t = match self.as_record(&t) {
                    Some(r) if r.fields.is_empty() => r.rest.clone().unwrap_or(Type::Any),
                    _ => Type::Any,
                };
                missing = true;
                continue;
            };
            let (found, may_miss) = self.attr_or(&t, &attr, name.span, default.is_some());
            (t, missing) = (found, missing || may_miss);
            if t == Type::Never {
                break;
            }
        }
        match default {
            Some(d) => {
                let d = self.infer(d, env);
                if missing { Type::union([t, d]) } else { t }
            }
            None => t,
        }
    }

    /// What is known where `cond` is true (or false).
    fn facts(&mut self, cond: &'a Expr, holds: bool, env: &Env) -> Vec<(String, Type)> {
        match &cond.kind {
            Kind::Not(e) => self.facts(e, !holds, env),
            Kind::Bin(op @ (Op::And | Op::Or), sides) if holds == (*op == Op::And) => {
                let mut all = self.facts(&sides[0], holds, env);
                let env = env.facts(all.clone());
                all.extend(self.facts(&sides[1], holds, &env));
                all
            }
            Kind::Bin(op @ (Op::Eq | Op::NotEq), sides) => {
                let null = |e: &Expr| matches!(&e.kind, Kind::Var(n) if &**n == "null");
                let e = match &**sides {
                    [e, n] if null(n) => e,
                    [n, e] if null(n) => e,
                    _ => return vec![],
                };
                self.only(e, holds == (*op == Op::Eq), |t| *t == Type::Null, env)
            }
            Kind::Call(f, args) if holds && last_name(f) == Some("pathExists") => match &args[0].kind {
                Kind::Path(p) => vec![(p.to_string(), Type::Path)],
                _ => vec![],
            },
            Kind::Call(f, args) if args.len() == 1 => match last_name(f).and_then(predicate) {
                Some(p) => self.only(&args[0], holds, p, env),
                None => vec![],
            },

            Kind::Call(f, args) if holds && last_name(f) == Some("hasAttr") => {
                let [Expr { kind: Kind::Str(name), .. }, from] = &**args else { return vec![] };
                let Some((k, _)) = key(from) else { return vec![] };
                let t = self.infer(from, env);
                let t = self.attr_or(&t, name, from.span, true).0;
                vec![(format!("{k}.{name}"), if t == Type::Never { Type::Any } else { t })]
            }
            Kind::HasAttr(from, path) if holds => {
                let Some((mut k, _)) = key(from) else { return vec![] };
                let mut t = self.infer(from, env);
                let mut all = vec![];
                for name in path {
                    let AttrNameKind::Static(attr) = &name.kind else { return all };
                    (t, _) = self.attr_or(&t, attr, name.span, true);
                    if t == Type::Never {
                        t = Type::Any; // It isn't known to have it, but it was asked.
                    }
                    k.push('.');
                    k.push_str(attr);
                    all.push((k.clone(), t.clone()));
                }
                all
            }
            _ => vec![],
        }
    }

    /// `e` is one of the types that `f` is true for, or false if not `holds`.
    fn only(
        &mut self,
        e: &'a Expr,
        holds: bool,
        f: impl Fn(&Type) -> bool,
        env: &Env,
    ) -> Vec<(String, Type)> {
        let Some((k, _)) = key(e) else { return vec![] };
        let t = self.infer(e, env);
        if t == Type::Any {
            return vec![];
        }
        let parts: Vec<_> = t.parts().iter().filter(|t| f(t) == holds || **t == Type::Any).cloned().collect();
        if parts.is_empty() { vec![] } else { vec![(k, Type::union(parts))] }
    }

    fn condition(&mut self, cond: &'a Expr, env: &Env) -> (Env, Env) {
        self.check(cond, &Type::Bool, env);
        (env.facts(self.facts(cond, true, env)), env.facts(self.facts(cond, false, env)))
    }

    /// The scope and the type of a set. If it is `rec`, the scope contains the
    /// set itself. With `needed`, its values have to be looked at even if
    /// nothing else needs them.
    fn attrs(&mut self, set: &'a Attrs, rec: bool, needed: bool, env: &Env) -> (Env, Record) {
        let first = self.lazies.len();
        self.lazies.resize_with(first + set.attrs.len() + set.from.len(), || Lazy::Done(Type::Any));
        let from = first + set.attrs.len();
        let mut vars = Vars::new();
        for (i, (name, attr)) in set.attrs.iter().enumerate() {
            let t = match (self.annotation(attr.comment), &attr.value) {
                (Some(t), _) => t,
                (None, Value::Inherit) => self.lookup(name, attr.span, env),
                (None, _) => Type::Lazy(first + i),
            };
            vars.insert(name.clone(), t);
        }
        let env = if rec { env.with(ScopeKind::Vars(vars.clone())) } else { env.clone() };
        for (i, e) in set.from.iter().enumerate() {
            self.lazies[from + i] = Lazy::Todo(Todo::Expr(e, env.clone()), true);
        }
        for (i, (name, attr)) in set.attrs.iter().enumerate() {
            self.lazies[first + i] = match &attr.value {
                Value::Expr(e) => Lazy::Todo(Todo::Expr(e, env.clone()), needed && attr.comment.is_none()),
                Value::InheritFrom(n) => {
                    Lazy::Todo(Todo::Attr(Type::Lazy(from + n), name.clone(), attr.span), true)
                }
                Value::Inherit => continue,
            };
        }
        for attr in set.attrs.values() {
            if let (Some(t), Value::Expr(e)) = (self.annotation(attr.comment), &attr.value) {
                self.check_annotated(e, &t, &env);
            }
        }
        let mut rest = None;
        for (name, value) in &set.dynamic {
            // One that is null leaves the attribute out.
            let t = self.infer(name, &env);
            self.expect(name.span, &t, &Type::union([Type::Str, Type::Path, Type::Null, Type::any_record()]));
            let t = self.infer(value, &env);
            rest = Some(Type::union([t].into_iter().chain(rest)));
        }
        let fields = vars.into_iter().map(|(n, t)| (n, Field::required(t))).collect();
        (env, Record { fields, rest })
    }

    /// Checks an expression against the type above it. In there, its type
    /// variables are types that nothing is known about.
    fn check_annotated(&mut self, e: &'a Expr, t: &Type, env: &Env) {
        self.check(e, &t.replace(&|v| Type::Named(v.clone())), env);
    }

    fn infer(&mut self, e: &'a Expr, env: &Env) -> Type {
        match &e.kind {
            Kind::Var(name) => self.lookup(name, e.span, env),
            Kind::Int(_) => Type::Int,
            Kind::Float(_) => Type::Float,
            Kind::Str(s) => Type::Text(s.clone()),
            Kind::Path(p) => {
                if self.find(p).is_some_and(|p| !p.exists()) && env.fact(p, "").is_none() {
                    self.no_file(e.span, p);
                }
                Type::Path
            }
            Kind::SearchPath(_) => Type::Path,
            Kind::Concat { parts, path } => {
                for part in parts.iter().filter(|p| !matches!(p.kind, Kind::Str(_) | Kind::Path(_))) {
                    self.coerce(part, env);
                }
                if *path { Type::Path } else { Type::Str }
            }
            Kind::Attrs(set) => Type::record(self.attrs(set, set.rec, true, env).1),
            Kind::List(list) => {
                let types: Vec<_> = list.iter().map(|e| self.infer(e, env)).collect();
                Type::list(Type::union(types))
            }
            Kind::Select(from, path, default) => self.select(from, path, default.as_deref(), env),
            Kind::HasAttr(from, path) => {
                self.infer(from, env);
                for name in path {
                    if let AttrNameKind::Dynamic(e) = &name.kind {
                        self.coerce(e, env);
                    }
                }
                Type::Bool
            }
            Kind::Lambda(l) => {
                let arg = match &l.formals {
                    None => Type::Any,
                    Some(f) => self.formals_type(f),
                };
                let env = self.lambda_env(l, &arg, env);
                let result = self.infer(&l.body, &env);
                Type::fun(arg, result)
            }
            Kind::Call(f, args) => self.call(f, args, env),
            Kind::Let(set, body) => {
                let (env, _) = self.attrs(set, true, true, env);
                self.infer(body, &env)
            }
            Kind::With(set, body) => {
                let env = self.with_env(set, env);
                self.infer(body, &env)
            }
            Kind::If(parts) => {
                let [cond, yes, no] = &**parts;
                let (yes_env, no_env) = self.condition(cond, env);
                let types = [self.infer(yes, &yes_env), self.infer(no, &no_env)];
                Type::union(types)
            }
            Kind::Assert(cond, body) => {
                let (env, _) = self.condition(cond, env);
                self.infer(body, &env)
            }
            Kind::Not(e) => {
                self.check(e, &Type::Bool, env);
                Type::Bool
            }
            Kind::Neg(e) => {
                self.check(e, &Type::Float, env);
                Type::Any
            }
            Kind::Bin(op, sides) => self.binary(*op, sides, env),
            Kind::CurPos => Type::any_record(),
            Kind::Typed(i, e) => match self.annotation(Some(*i)) {
                Some(t) => {
                    self.check_annotated(e, &t, env);
                    t
                }
                None => self.infer(e, env),
            },
        }
    }

    fn binary(&mut self, op: Op, sides: &'a [Expr; 2], env: &Env) -> Type {
        if let (Op::Update, [Expr { kind: Kind::Call(f, _), .. }, more]) = (op, sides) {
            let keeps = matches!(&more.kind, Kind::Attrs(set)
                if set.dynamic.is_empty() && !set.attrs.contains_key("default"));
            self.replaced = (!keeps).then_some(f.span);
        }
        let [a, b] = sides;
        match op {
            Op::And | Op::Or | Op::Impl => {
                let (yes, no) = self.condition(a, env);
                self.check(b, &Type::Bool, if op == Op::Or { &no } else { &yes });
                Type::Bool
            }
            Op::Eq | Op::NotEq | Op::Less | Op::Greater | Op::LessEq | Op::GreaterEq => {
                self.infer(a, env);
                self.infer(b, env);
                Type::Bool
            }
            Op::Sub | Op::Mul | Op::Div => {
                self.check(a, &Type::Float, env);
                self.check(b, &Type::Float, env);
                let types = [self.infer(a, env), self.infer(b, env)];
                if types == [Type::Int, Type::Int] { Type::Int } else { Type::Any }
            }
            Op::Add => {
                let ta = match &a.kind {
                    Kind::Path(p) if self.starts_a_name(p) => Type::Path,
                    _ => self.infer(a, env),
                };
                let tb = self.infer(b, env);
                let number = |t: &Type| t.parts().iter().all(|t| matches!(t, Type::Int | Type::Float));
                match (&ta, &tb) {
                    (Type::Any, _) => Type::Any,
                    (Type::Int, Type::Int) => Type::Int,
                    (Type::Float, b) if number(b) => Type::Float,
                    (a, Type::Float) if number(a) => Type::Float,
                    (a, b) if number(a) && (number(b) || *b == Type::Any) => {
                        Type::union([Type::Int, Type::Float])
                    }
                    // It may be numbers, or else strings.
                    (a, b) if !self.typed && [a, b].iter().all(|t| t.parts().iter().any(number)) => Type::Any,
                    (Type::Path, _) => {
                        self.coercible(b.span, &tb);
                        Type::Path
                    }
                    _ => {
                        self.coercible(a.span, &ta);
                        self.coercible(b.span, &tb);
                        Type::Str
                    }
                }
            }
            Op::Concat => {
                let mut elements = Vec::new();
                for e in [a, b] {
                    let t = self.infer(e, env);
                    self.expect(e.span, &t, &Type::list(Type::Any));
                    let t = self.expand(&t);
                    elements.extend(t.parts().iter().map(|t| match t {
                        Type::List(t) => (**t).clone(),
                        _ => Type::Any,
                    }));
                }
                Type::list(Type::union(elements))
            }
            Op::Update => {
                let (ta, tb) = (self.infer(a, env), self.infer(b, env));
                for (e, t) in [(a, &ta), (b, &tb)] {
                    self.expect(e.span, t, &Type::any_record());
                }
                match (self.as_record(&ta), self.as_record(&tb)) {
                    (Some(a), Some(b)) => Type::record(self.merge(&a, &b)),
                    _ => Type::Any,
                }
            }
        }
    }

    fn with_env(&mut self, set: &'a Expr, env: &Env) -> Env {
        let from_lib = key(set).is_some_and(|(_, root)| root == "lib");
        if self.typed && !from_lib {
            let message = "`with` hides where names come from; in a typed file only `with lib` is allowed";
            self.error(set.span, "type.with", message);
        }
        let t = self.infer(set, env);
        env.with(ScopeKind::With(t))
    }

    fn formals_type(&mut self, f: &Formals) -> Type {
        let field = |f: &Formal| Field {
            ty: self.annotation(f.comment).unwrap_or(Type::Any),
            optional: f.default.is_some(),
        };
        Type::record(Record {
            fields: f.list.iter().map(|f| (f.name.clone(), field(f))).collect(),
            rest: f.ellipsis.then_some(Type::Any),
        })
    }

    /// The scope of the body of a function that gets an `arg`.
    fn lambda_env(&mut self, l: &'a Lambda, arg: &Type, env: &Env) -> Env {
        let mut vars = Vars::new();
        let Some(formals) = &l.formals else {
            let (name, _) = l.arg.as_ref().expect("has an argument");
            vars.insert(name.clone(), arg.clone());
            return env.with(ScopeKind::Vars(vars));
        };
        let record = self.as_record(arg);
        let first = self.lazies.len();
        self.lazies.resize_with(first + formals.list.len(), || Lazy::Done(Type::Any));
        for (i, f) in formals.list.iter().enumerate() {
            let field = record.as_ref().and_then(|r| {
                let rest = || r.rest.clone().map(|ty| Field { ty, optional: true });
                r.fields.get(&f.name).cloned().or_else(rest)
            });
            let ty = match field {
                Some(Field { ty: Type::Any, .. }) | None => Type::Any,
                Some(Field { ty, optional: false }) => ty,
                Some(Field { ty, optional: true }) if f.default.is_none() => ty,
                Some(Field { ty, .. }) => Type::union([self.resolve(&ty), Type::Lazy(first + i)]),
            };
            vars.insert(f.name.clone(), ty);
        }
        if let Some((name, _)) = &l.arg {
            let whole = match (arg, &record) {
                // callPackage only gives what a function asks for.
                (Type::Named(n), Some(r)) if is_scope(n) => {
                    let asked = |f: &Formal| Some((f.name.clone(), r.fields.get(&f.name)?.clone()));
                    let fields = formals.list.iter().filter_map(asked).collect();
                    Type::record(Record { fields, rest: r.rest.clone() })
                }
                _ => arg.clone(),
            };
            vars.insert(name.clone(), whole);
        }
        let env = env.with(ScopeKind::Vars(vars));
        for (i, f) in formals.list.iter().enumerate() {
            if let Some(d) = &f.default {
                self.lazies[first + i] = Lazy::Todo(Todo::Expr(d, env.clone()), true);
            }
        }
        env
    }

    /// Checks a function that is called with a `param`.
    fn check_lambda(&mut self, l: &'a Lambda, param: &Type, result: &Type, env: &Env) {
        let package = matches!(param, Type::Named(n) if is_scope(n) || &**n == "FlakeInputs");
        if let (Some(f), Some(r)) = (&l.formals, self.as_record(param)) {
            for formal in &f.list {
                if self.is_probed(formal.span) {
                    self.could_have(param);
                    let ty = r.fields.get(&formal.name).map_or(Type::Any, |f| f.ty.clone());
                    self.probed(formal.span, &ty);
                }
                match r.fields.get(&formal.name) {
                    None if r.rest.is_none() && formal.default.is_none() => {
                        let hint = did_you_mean(&formal.name, r.fields.keys());
                        let (code, message) = match package {
                            true => ("type.no-package", format!("nixpkgs has no '{}'{hint}", formal.name)),
                            false => ("type.mismatch", format!("callers don't give '{}'{hint}", formal.name)),
                        };
                        self.misspelt(formal.span, code, message, hint);
                    }
                    Some(field) if field.optional && formal.default.is_none() => {
                        let message =
                            format!("callers may leave out '{}', so it needs a default", formal.name);
                        self.error(formal.span, "type.mismatch", message);
                    }
                    _ => {}
                }
            }
            // callPackage only gives what a function asks for.
            if !f.ellipsis && !package {
                let known = |n: &Name| f.list.iter().any(|f| f.name == *n);
                if let Some(name) = r.fields.keys().find(|n| !known(n)) {
                    self.error(
                        f.span,
                        "type.mismatch",
                        format!("callers can give '{name}', which this doesn't take"),
                    );
                }
            }
        }
        let env = self.lambda_env(l, param, env);
        self.check(&l.body, result, &env);
    }

    /// Checks a set literal against a record.
    fn check_attrs(&mut self, e: &'a Expr, set: &'a Attrs, expected: &Record, env: &Env) {
        let (inner, record) = self.attrs(set, set.rec, false, env);
        let mut misspelt = Vec::new();
        // The arguments of builders, fetchers and `mkShell`. They become
        // variables of the build, which Nix makes from most values.
        let builds = ["dontStrip", "curlOpts", "shellHook", "fetchSubmodules", "sha256", "desktopName"];
        let builds = builds.iter().any(|n| expected.fields.contains_key(*n));
        for (name, attr) in &set.attrs {
            let want = match (expected.fields.get(name), &expected.rest) {
                (Some(f), _) => f.ty.clone(),
                (None, Some(rest)) => {
                    // Allowed, but more likely a mistake.
                    let absent = expected.fields.keys().filter(|n| !set.attrs.contains_key(*n));
                    if let Some(n) = absent.filter(|n| slip(name, n)).min() {
                        let message = format!("'{name}' looks like a misspelt '{n}'");
                        let meant = Meant { len: name.len(), name: Some(n.clone()), unclear: false };
                        self.misspelt(attr.span, "type.misspelt", message, meant);
                        misspelt.push(n);
                    }
                    rest.clone()
                }
                (None, None) => {
                    let hint = did_you_mean(name, expected.fields.keys());
                    let message = format!("attribute '{name}' is not expected{hint}");
                    self.misspelt(attr.span, "type.unexpected", message, hint);
                    Type::Any
                }
            };
            if self.is_probed(attr.span) {
                let absent =
                    expected.fields.iter().filter(|(n, _)| !set.attrs.contains_key(*n) || *n == name);
                self.could_be(absent.map(|(n, f)| (n, &f.ty)));
                self.probed(attr.span, &want);
            }
            let strict = self.loose.len();
            // `stdenv` goes through the lists of inputs itself.
            let inputs = Type::list(Type::Named("DrvInput".into()));
            if builds && want != inputs {
                self.loosen(&want);
            }
            match (&attr.value, attr.comment) {
                (Value::Expr(value), None) => self.check(value, &want, &inner),
                _ => {
                    let found = record.fields[name].ty.clone();
                    self.expect(attr.span, &found, &want);
                }
            }
            self.loose.truncate(strict);
        }
        if !set.dynamic.is_empty() {
            return;
        }
        let missing: Vec<_> = expected
            .fields
            .iter()
            .filter(|(n, f)| !f.optional && !set.attrs.contains_key(*n) && !misspelt.contains(n))
            .collect();
        if let [(name, f), ..] = missing[..] {
            self.error(e.span, "type.missing", format!("attribute '{name}' : {} is missing", f.ty));
        }
    }

    fn check(&mut self, e: &'a Expr, expected: &Type, env: &Env) {
        let expected = self.resolve(expected);
        if expected == Type::Any {
            self.infer(e, env);
            return;
        }
        if let Type::Named(n) = &expected {
            if let (Some(scope), Kind::Lambda(l)) = (self.scope_of(n), &e.kind) {
                return self.check_lambda(l, &scope, &Type::Any, env);
            }
            if self.check_module(e, n, env) {
                return;
            }
        }
        let expanded = self.expand(&expected);
        let one = |f: &dyn Fn(&Type) -> bool| {
            let mut all = expanded.parts().iter().filter(|t| f(t));
            all.next().filter(|_| all.next().is_none()).cloned()
        };
        match &e.kind {
            // Rather a set of options than a derivation, if it may be either.
            Kind::Attrs(set) => match one(&|t| match t {
                Type::Record(r) => !r.fields.contains_key("drvPath"),
                t => matches!(t, Type::Fix(_)),
            })
            .or_else(|| one(&|t| matches!(t, Type::Record(_) | Type::Fix(_))))
            {
                Some(Type::Fix(t)) => return self.check(e, &t, env),
                Some(Type::Record(r)) => return self.check_attrs(e, set, &r, env),
                _ => {}
            },
            Kind::Lambda(l) => match one(&|t| matches!(t, Type::Fun(_) | Type::Fix(_))) {
                Some(Type::Fun(f)) => return self.check_lambda(l, &f.0, &f.1, env),
                Some(Type::Fix(t)) => return self.check_fix(l, &t, env),
                _ => {}
            },
            Kind::List(list) => {
                if let Some(Type::List(t)) = one(&|t| matches!(t, Type::List(_))) {
                    list.iter().for_each(|e| self.check(e, &t, env));
                    return;
                }
            }
            Kind::Let(set, body) => {
                let (env, _) = self.attrs(set, true, true, env);
                return self.check(body, &expected, &env);
            }
            Kind::With(set, body) => {
                let env = self.with_env(set, env);
                return self.check(body, &expected, &env);
            }
            Kind::If(parts) => {
                let [cond, yes, no] = &**parts;
                let (yes_env, no_env) = self.condition(cond, env);
                self.check(yes, &expected, &yes_env);
                return self.check(no, &expected, &no_env);
            }
            Kind::Assert(cond, body) => {
                let (env, _) = self.condition(cond, env);
                return self.check(body, &expected, &env);
            }
            // What modules define can be wrapped in these.
            Kind::Call(f, args) => match (last_name(f), &args[..]) {
                (Some("mkIf"), [cond, value]) => {
                    self.infer(f, env);
                    let (env, _) = self.condition(cond, env);
                    return self.check(value, &expected, &env);
                }
                (Some("mkMerge"), [values]) => {
                    self.infer(f, env);
                    return self.check(values, &Type::list(expected), env);
                }
                (Some("mkOverride" | "mkOrder"), [_, value])
                | (
                    Some(
                        "mkDefault"
                        | "mkForce"
                        | "mkBefore"
                        | "mkAfter"
                        | "mkOptionDefault"
                        | "mkVMOverride"
                        | "mkImageMediaOverride",
                    ),
                    [value],
                ) => {
                    self.infer(f, env);
                    return self.check(value, &expected, env);
                }
                _ => {}
            },
            Kind::Bin(Op::Concat, sides) if matches!(expanded, Type::List(_)) => {
                return sides.iter().for_each(|e| self.check(e, &expected, env));
            }
            _ => {}
        }
        let found = self.infer(e, env);
        self.expect(e.span, &found, &expected);
    }

    /// Checks a function or a set as a module of NixOS, if `ty` is the type of
    /// one. Other expressions, such as `import ./x.nix`, may give anything.
    fn check_module(&mut self, e: &'a Expr, ty: &Name, env: &Env) -> bool {
        match &e.kind {
            Kind::Lambda(l) => {
                let Some(arguments) = nixos::arguments(ty) else { return false };
                self.check_lambda(l, &arguments, &Type::Named(ty.clone()), env);
            }
            Kind::Attrs(set) => {
                let split = set.attrs.contains_key("config") || set.attrs.contains_key("options");
                let Some((mut all, options)) = nixos::definitions(ty, split) else { return false };
                if let Some(options) = options.and_then(|t| self.as_record(&t)) {
                    all.rest = options.rest.clone();
                    all.fields.extend(options.fields.iter().map(|(n, f)| (n.clone(), f.clone())));
                }
                self.check_attrs(e, set, &all, env);
            }
            _ => return false,
        }
        true
    }

    /// Checks `finalAttrs: { … }`, where `finalAttrs` is the set itself with
    /// what later overrides change.
    fn check_fix(&mut self, l: &'a Lambda, t: &Rc<Type>, env: &Env) {
        // The argument is lazy and needs the scope that contains it.
        let arg = Type::Lazy(self.lazies.len());
        self.lazies.push(Lazy::Done(Type::Any));
        let Type::Lazy(i) = arg else { unreachable!() };
        let env = self.lambda_env(l, &arg, env);
        // Some builders also take `finalAttrs: previousAttrs: { … }`.
        let all = self.expand(t);
        let sets = all.parts().iter().filter(|t| !matches!(t, Type::Fun(_))).cloned();
        let base = Rc::new(Type::union(sets));
        self.lazies[i] = Lazy::Todo(Todo::Final(base, &l.body, env.clone()), false);
        self.check(&l.body, t, &env);
    }

    /// `callPackage f args`: `f` gets `args`, and the rest from nixpkgs.
    fn call_package(&mut self, f: &'a Expr, args: &'a Expr, env: &Env) -> Type {
        let callee = match &f.kind {
            Kind::Path(p) => self.import(p, f.span),
            _ => self.infer(f, env),
        };
        let given = self.infer(args, env);
        let Type::Fun(fun) = self.expand(&callee) else { return Type::Any };
        let nixpkgs = self.as_record(&Type::Named("Nixpkgs".into()));
        let records = (self.as_record(&fun.0), self.as_record(&given), nixpkgs);
        let (Some(params), Some(given), Some(nixpkgs)) = records else { return Type::Any };
        for (name, g) in &given.fields {
            // Where it is, if it is written here.
            let span = match &args.kind {
                Kind::Attrs(set) => set.attrs.get(name).map_or(args.span, |a| a.span),
                _ => args.span,
            };
            match params.fields.get(name) {
                Some(p) => self.expect(span, &g.ty, &p.ty),
                None if params.rest.is_none() => {
                    let hint = did_you_mean(name, params.fields.keys());
                    let message = format!("the function doesn't take '{name}'{hint}");
                    self.misspelt(span, "type.unexpected", message, hint);
                }
                None => {}
            }
        }
        for (name, p) in &params.fields {
            let there = given.fields.contains_key(name) || nixpkgs.fields.contains_key(name);
            if !p.optional && !there && given.rest.is_none() && nixpkgs.rest.is_none() {
                let message = format!("the function needs '{name}', which nixpkgs doesn't have");
                self.error(f.span, "type.missing", message);
            }
        }
        match self.expand(&fun.1) {
            // It adds `override`.
            Type::Record(r) if matches!(fun.1, Type::Record(_) | Type::Lazy(_)) => {
                let mut r = (*r).clone();
                for name in ["override", "overrideDerivation"] {
                    r.fields.entry(name.into()).or_insert(Field::required(Type::Any));
                }
                Type::record(r)
            }
            _ => self.resolve(&fun.1),
        }
    }

    fn call(&mut self, f: &'a Expr, mut args: &'a [Expr], env: &Env) -> Type {
        let mut callee = self.infer(f, env);
        match (&callee, args) {
            (Type::Named(n), [path, rest @ ..]) if &**n == "Import" => {
                let imported = match &path.kind {
                    Kind::Path(p) => self.import(p, path.span),
                    Kind::SearchPath(p) if &**p == "nixpkgs" => {
                        Type::fun(Type::any_record(), Type::Named("Nixpkgs".into()))
                    }
                    _ => {
                        self.infer(path, env);
                        Type::Any
                    }
                };
                (callee, args) = (imported, rest);
            }
            (Type::Named(n), [function, given, rest @ ..]) if &**n == "CallPackage" => {
                (callee, args) = (self.call_package(function, given, env), rest);
            }
            _ => {}
        }
        if args.is_empty() {
            return callee;
        }
        if let (Some("mkPackageOption"), [pkgs, name, more, ..]) = (last_name(f), args)
            && self.replaced != Some(f.span)
        {
            self.package_option(pkgs, name, more, env);
        }
        if last_name(f) == Some("pathExists") {
            return Type::Bool; // Whatever the path is.
        }
        let mut found: BTreeMap<Name, Type> = BTreeMap::new();
        // Functions wait until the other arguments say what they are given.
        let mut waiting: Vec<(&'a Expr, Type)> = Vec::new();
        let mut env = env.clone();
        let lazy_arg = matches!(
            last_name(f),
            Some("optional" | "optionals" | "optionalString" | "optionalAttrs" | "mkIf")
        );
        for (i, arg) in args.iter().enumerate() {
            let expanded = self.expand(&callee);
            let fun = match &expanded {
                Type::Fun(fun) => fun.clone(),
                Type::Any | Type::Never | Type::Var(_) | Type::Union(_) => Rc::new((Type::Any, Type::Any)),
                Type::Record(r) if r.rest.is_some() || r.fields.contains_key("__functor") => {
                    Rc::new((Type::Any, Type::Any))
                }
                _ => {
                    let what = if i == 0 { "this is" } else { "after its arguments, this is" };
                    self.error(f.span, "type.not-a-function", format!("{what} {callee}, not a function"));
                    Rc::new((Type::Any, Type::Any))
                }
            };
            let param = &fun.0;
            let strict = self.loose.len();
            // These give back what they get, or make a string of it.
            let passes = matches!(
                (last_name(f), i),
                (Some("optionals" | "optionalString" | "writeText"), 1)
                    | (Some("runCommand"), 2)
                    | (Some("splitString" | "nameValuePair" | "addErrorContext"), 0)
            );
            if !param.has_vars() {
                if passes {
                    self.loosen(param);
                }
                self.check(arg, param, &env);
            } else if matches!(arg.kind, Kind::Lambda(_)) {
                waiting.push((arg, param.clone()));
            } else {
                // Another generic function has type variables of its own.
                let t = self.infer(arg, &env).replace(&|_| Type::Any);
                self.bind(param, &t, &mut found, 0);
                let param = param.replace(&|v| found.get(v).cloned().unwrap_or(Type::Any));
                if passes {
                    self.loosen(&param);
                }
                self.expect(arg.span, &t, &param);
            }
            self.loose.truncate(strict);
            if i == 0 && lazy_arg {
                env = env.facts(self.facts(arg, true, &env));
            }
            callee = fun.1.clone();
        }
        for (arg, param) in waiting {
            let known = param.replace(&|v| found.get(v).cloned().unwrap_or(Type::Any));
            let (Kind::Lambda(l), Type::Fun(known), Type::Fun(fun)) = (&arg.kind, &known, &param) else {
                self.check(arg, &known, &env);
                continue;
            };
            // Of `x: y: …` for `a -> b -> c`, look at the innermost body.
            let (mut l, mut env, mut known, mut fun) = (&**l, env.clone(), known.clone(), fun.clone());
            loop {
                env = self.lambda_env(l, &known.0, &env);
                match (&l.body.kind, known.1.clone(), fun.1.clone()) {
                    (Kind::Lambda(next), Type::Fun(k), Type::Fun(f)) => (l, known, fun) = (next, k, f),
                    _ => break,
                }
            }
            let result = self.infer(&l.body, &env);
            self.bind(&fun.1, &result, &mut found, 0);
            let want = fun.1.replace(&|v| found.get(v).cloned().unwrap_or(Type::Any));
            self.expect(l.body.span, &result, &want);
        }
        let result = callee.replace(&|v| found.get(v).cloned().unwrap_or(Type::Any));
        if let (Some("filter"), [Expr { kind: Kind::Lambda(l), .. }, list]) = (last_name(f), args) {
            return self.filtered(l, list, &env).unwrap_or(result);
        }
        self.resolve(&result)
    }

    /// `mkPackageOption pkgs "hello" { }` has the default `pkgs.hello`. Another
    /// one may be in the set, also as a list of names, or `null` for none.
    fn package_option(&mut self, pkgs: &'a Expr, name: &'a Expr, more: &'a Expr, env: &Env) {
        let Kind::Attrs(more) = &more.kind else { return };
        let default = match more.attrs.get("default").map(|a| &a.value) {
            None if more.dynamic.is_empty() => name,
            Some(Value::Expr(default)) => default,
            _ => return,
        };
        let path = match &default.kind {
            Kind::List(path) => &path[..],
            _ => std::slice::from_ref(default),
        };
        let mut set = self.infer(pkgs, env);
        for part in path {
            let Kind::Str(name) = &part.kind else { return };
            set = self.attr(&set, name, part.span);
            // More often a package that was removed than a typo, so `--fix`
            // should not take another one.
            let wrong = self.out.iter().find(|d| d.start == part.span.start && d.fix.is_some()).cloned();
            if let Some(mut d) = wrong {
                self.out.remove(&d);
                d.fix = None;
                self.out.insert(d);
            }
        }
    }

    /// `filter (x: x != null) list`: a list of what the condition says.
    fn filtered(&mut self, l: &'a Lambda, list: &'a Expr, env: &Env) -> Option<Type> {
        let (name, _) = l.arg.as_ref()?;
        let Type::List(t) = self.infer(list, env) else { return None };
        let env = self.lambda_env(l, &t, env);
        let facts = self.facts(&l.body, true, &env);
        facts.into_iter().rev().find(|(k, _)| **k == **name).map(|(_, t)| Type::list(t))
    }

    /// Finds what the variables in `param` stand for if it is given an `arg`.
    fn bind(&mut self, param: &Type, arg: &Type, found: &mut BTreeMap<Name, Type>, depth: usize) {
        if !param.has_vars() || depth > 20 {
            return;
        }
        let shown = self.resolve(arg);
        if let Type::Var(v) = param {
            let old = found.remove(v).unwrap_or(Type::Never);
            // A function of its own variables can be used for anything.
            let new = shown.replace(&|_| Type::Any);
            found.insert(v.clone(), Type::union([old, new]));
            return;
        }
        let arg = self.expand(&shown);
        if let Type::Union(params) = param {
            // What fits the parts without variables isn't for the others.
            let (vars, plain): (Vec<_>, Vec<_>) = params.iter().partition(|p| p.has_vars());
            let mut left = Vec::new();
            for part in shown.parts() {
                let mut fits = false;
                for p in &plain {
                    fits |= self.assignable(part, p, 0).is_ok();
                }
                if !fits {
                    left.push(part.clone());
                }
            }
            let left = Type::union(left);
            return vars.into_iter().for_each(|p| self.bind(p, &left, found, depth + 1));
        }
        for part in arg.parts() {
            match (param, part) {
                (_, Type::Any) => {
                    let vars = std::cell::RefCell::new(BTreeSet::new());
                    param.replace(&|v| {
                        vars.borrow_mut().insert(v.clone());
                        Type::Any
                    });
                    found.extend(vars.into_inner().into_iter().map(|v| (v, Type::Any)));
                }
                (Type::List(p), Type::List(a)) => self.bind(p, a, found, depth + 1),
                (Type::Fun(p), Type::Fun(a)) => self.bind(&p.1, &a.1, found, depth + 1),
                (Type::Record(p), Type::Record(a)) => {
                    for (name, f) in &a.fields {
                        match (p.fields.get(name), &p.rest) {
                            (Some(p), _) => self.bind(&p.ty, &f.ty, found, depth + 1),
                            (None, Some(rest)) => self.bind(rest, &f.ty, found, depth + 1),
                            _ => {}
                        }
                    }
                    if let (Some(p), Some(a)) = (&p.rest, &a.rest) {
                        self.bind(p, a, found, depth + 1);
                    }
                }
                _ => {}
            }
        }
    }
}

/// Says that something is wrong in an attribute.
fn inside(name: &str, reason: &str) -> String {
    match reason.strip_prefix("in attribute '") {
        Some(rest) => format!("in attribute '{name}.{rest}"),
        None => format!("in attribute '{name}': {reason}"),
    }
}
