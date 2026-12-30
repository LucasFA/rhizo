//! Which options of NixOS a file uses, without evaluating it.
//!
//! What a module sets is found by following the sets that it consists of,
//! also through `mkIf` and the like and names of the file, and what it reads by
//! following `config` to where it is used (`cfg = config.services.a;`). Names
//! that are computed are not found, nor what goes through other files.

use std::collections::BTreeMap;

use crate::ast::{AttrName, AttrNameKind, Attrs, Expr, Kind, Name, Op, Value};
use crate::scope::{Env, Scope, literal, select};
use crate::{File, Span};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum UseKind {
    /// It has the option, or others below it.
    Declares,
    Sets,
    Reads,
    /// As a list of names, such as in `mkRenamedOptionModule`.
    Names,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Use {
    pub kind: UseKind,
    /// What was asked for, or the option just below it.
    pub option: Vec<String>,
    /// The first place.
    pub span: Span,
}

/// How a file uses an option, or a set of them such as `services.nginx`: each
/// option once for each kind, in the order of the file.
pub fn uses(file: &File, option: &[String]) -> Vec<Use> {
    let mut finder = Finder { option, found: BTreeMap::new() };
    let env = Env::default();
    finder.module(&file.root, &env);
    finder.expr(&file.root, &env);
    let found = &finder.found;
    // `cfg = config.services.a;` says nothing if there is `cfg.b` too.
    let more = |(kind, path): &(UseKind, Vec<String>)| {
        path.len() == option.len() && found.keys().any(|(k, p)| k == kind && p.len() > path.len())
    };
    let uses = found.iter().filter(|(key, _)| !more(key));
    let mut uses: Vec<Use> =
        uses.map(|((kind, option), span)| Use { kind: *kind, option: option.clone(), span: *span }).collect();
    uses.sort_by_key(|u| (u.span.start, u.kind));
    uses
}

/// How many names are followed one after the other. Functions may call
/// themselves.
pub(crate) const DEEP: usize = 6;

/// Functions whose last argument is a part of the module.
pub(crate) const TRANSPARENT: [&str; 11] = [
    "mkIf",
    "mkForce",
    "mkDefault",
    "mkOverride",
    "mkOrder",
    "mkBefore",
    "mkAfter",
    "mkVMOverride",
    "mkImageMediaOverride",
    "mkAssert",
    "optionalAttrs",
];

/// Others that have parts of a module.
const PARTS: [&str; 2] = ["mkMerge", "recursiveUpdate"];

/// Attributes that have a module, sets of modules, and lists of them.
const ONE: [&str; 7] =
    ["configuration", "defaults", "machine", "nixosModule", "value", "vmVariant", "vmVariantWithBootLoader"];
const SET: [&str; 3] = ["containers", "nixosModules", "nodes"];
const LIST: [&str; 3] = ["extraModules", "imports", "modules"];

struct Finder<'o> {
    option: &'o [String],
    found: BTreeMap<(UseKind, Vec<String>), Span>,
}

/// A part of a module: the options that its value has.
#[derive(Clone)]
struct Part {
    path: Vec<Name>,
    /// Below `options`, not `config`.
    declares: bool,
    /// Where the name is.
    span: Span,
    depth: usize,
}

fn text(name: &AttrName) -> Option<&Name> {
    match &name.kind {
        AttrNameKind::Static(name) => Some(name),
        AttrNameKind::Dynamic(_) => None,
    }
}

/// `mkIf` of `lib.mkIf`.
pub(crate) fn function(e: &Expr) -> &str {
    match &e.kind {
        Kind::Var(name) => name,
        Kind::Select(_, path, None) => path.last().and_then(text).map_or("", |n| n),
        _ => "",
    }
}

/// The elements of a list, as far as they are written there.
pub(crate) fn elements<'a>(e: &'a Expr, all: &mut Vec<&'a Expr>) {
    match &e.kind {
        Kind::List(list) => all.extend(list),
        Kind::Bin(Op::Concat, both) => both.iter().for_each(|e| elements(e, all)),
        Kind::Call(f, args) => match (function(f), args.last()) {
            ("optionals", Some(list)) => elements(list, all),
            ("optional", Some(one)) => all.push(one),
            _ => {}
        },
        _ => {}
    }
}

/// `services.a`, if this is `config.services.a` or a name for it.
fn config<'a>(e: &'a Expr, env: &Env<'a>, depth: usize) -> Option<Vec<Name>> {
    if depth > DEEP {
        return None;
    }
    match &e.kind {
        Kind::Typed(_, e) => config(e, env, depth),
        Kind::Var(name) => {
            match env.lookup(name, 0) {
                Some(def) => match (def.value, def.from) {
                    (Some((e, env)), _) => return config(e, &env, depth + 1),
                    (_, Some((from, env))) => return below(from, name, &env, depth + 1),
                    _ => {}
                },
                None if !matches!(&**name, "config" | "options") => {
                    return env.scopes().find_map(|(scope, around)| match scope {
                        Scope::With(set) => below(set, name, around, depth + 1),
                        _ => None,
                    });
                }
                None => {}
            }
            matches!(&**name, "config" | "options").then(Vec::new)
        }
        Kind::Select(from, path, _) => member(from, path, env, depth),
        _ => None,
    }
}

fn below<'a>(from: &'a Expr, name: &Name, env: &Env<'a>, depth: usize) -> Option<Vec<Name>> {
    let mut path = config(from, env, depth)?;
    path.push(name.clone());
    Some(path)
}

/// The same for `from.path`, up to the first name in it that is computed.
fn member<'a>(from: &'a Expr, path: &'a [AttrName], env: &Env<'a>, depth: usize) -> Option<Vec<Name>> {
    let names = |path: &[AttrName]| path.iter().map_while(|n| text(n).cloned()).collect::<Vec<_>>();
    if let Some(mut all) = config(from, env, depth) {
        all.extend(names(path));
        return Some(all);
    }
    for i in (1..=path.len()).rev() {
        if let Some((value, env)) = select(from, &path[..i], env, 0).and_then(|def| def.value) {
            let mut all = config(value, &env, depth + 1)?;
            all.extend(names(&path[i..]));
            return Some(all);
        }
    }
    // Of another machine: `nodes.server.config.services.a`.
    let mut names = names(path);
    let at = names.iter().rposition(|n| &**n == "config")?;
    Some(names.split_off(at + 1))
}

impl Finder<'_> {
    /// Notes the use of an option, if it is one of those.
    fn found(&mut self, kind: UseKind, path: &[Name], span: Span) {
        let n = self.option.len();
        if path.len() >= n && self.leads(&path[..n]) {
            let path = path.iter().take(n + 1).map(|name| name.to_string()).collect();
            let first = self.found.entry((kind, path)).or_insert(span);
            if span.start < first.start {
                *first = span;
            }
        }
    }

    /// Whether the option is there or below.
    fn leads(&self, path: &[Name]) -> bool {
        path.len() <= self.option.len() && path.iter().zip(self.option).all(|(a, b)| **a == **b)
    }

    fn module<'a>(&mut self, e: &'a Expr, env: &Env<'a>) {
        self.part(e, env, &Part { path: Vec::new(), declares: false, span: e.span, depth: 0 });
    }

    /// Looks for what a part of a module sets or declares. `part.path` leads
    /// to the option.
    fn part<'a>(&mut self, e: &'a Expr, env: &Env<'a>, part: &Part) {
        let here = part.path.len() == self.option.len();
        let deeper = || Part { depth: part.depth + 1, ..part.clone() };
        match &e.kind {
            _ if part.depth > DEEP => {}
            _ if here && part.declares => self.found(UseKind::Declares, &part.path, part.span),
            Kind::Attrs(set) if !here || !set.attrs.is_empty() || !set.dynamic.is_empty() => {
                self.attrs_of_part(set, env, part);
                if here && !set.dynamic.is_empty() {
                    self.found(UseKind::Sets, &part.path, part.span);
                }
            }
            Kind::Typed(_, e) => self.part(e, env, part),
            Kind::Let(set, body) => self.part(body, &env.with(Scope::Set(set)), part),
            Kind::With(set, body) => self.part(body, &env.with(Scope::With(set)), part),
            Kind::Assert(_, body) => self.part(body, env, part),
            Kind::If(all) => all[1..].iter().for_each(|e| self.part(e, env, part)),
            Kind::Bin(Op::Update, both) => both.iter().for_each(|e| self.part(e, env, part)),
            Kind::Lambda(l) if part.path.is_empty() => self.part(&l.body, &env.with(Scope::Lambda(l)), part),
            Kind::Call(f, args) => {
                let name = function(f);
                match args.last() {
                    Some(list) if name == "mkMerge" => {
                        let mut all = Vec::new();
                        elements(list, &mut all);
                        all.iter().for_each(|e| self.part(e, env, part));
                        if all.is_empty() && here {
                            self.found(UseKind::Sets, &part.path, part.span);
                        }
                    }
                    Some(e) if TRANSPARENT.contains(&name) => self.part(e, env, part),
                    _ if name == "recursiveUpdate" => args.iter().for_each(|e| self.part(e, env, part)),
                    _ if here => self.found(UseKind::Sets, &part.path, part.span),
                    last => {
                        // A function of this file, or one that takes a module.
                        if let Some((e, env)) = value(f, env) {
                            self.result(e, &env, &deeper());
                        }
                        if part.path.is_empty() {
                            last.iter().for_each(|e| self.part(e, env, part));
                        }
                    }
                }
            }
            Kind::Var(_) | Kind::Select(..) => match value(e, env) {
                Some((e, env)) => self.part(e, &env, &deeper()),
                None if here => self.found(UseKind::Sets, &part.path, part.span),
                None => {}
            },
            _ if here => self.found(UseKind::Sets, &part.path, part.span),
            _ => {}
        }
    }

    /// What a function gives, if it is one.
    fn result<'a>(&mut self, e: &'a Expr, env: &Env<'a>, part: &Part) {
        match &e.kind {
            Kind::Typed(_, e) => self.result(e, env, part),
            Kind::Lambda(l) => {
                let env = env.with(Scope::Lambda(l));
                match &l.body.kind {
                    Kind::Lambda(_) => self.result(&l.body, &env, part),
                    _ => self.part(&l.body, &env, part),
                }
            }
            _ => {}
        }
    }

    fn attrs_of_part<'a>(&mut self, set: &'a Attrs, env: &Env<'a>, part: &Part) {
        let inner = env.inside(set);
        for (name, attr) in &set.attrs {
            let mut next = Part { span: attr.span, ..part.clone() };
            match &**name {
                "config" if part.path.is_empty() && !part.declares => {}
                "options" if part.path.is_empty() && !part.declares => next.declares = true,
                _ => next.path.push(name.clone()),
            }
            if next.path.len() > self.option.len() {
                self.found(UseKind::Sets, &next.path, attr.span);
            } else if self.leads(&next.path) {
                let inherited = |env: &Env<'a>| env.lookup(name, 0).and_then(|def| def.value);
                let value = match &attr.value {
                    Value::Expr(e) => Some((e, inner.clone())),
                    Value::Inherit => inherited(env),
                    // As if the set was around it.
                    Value::InheritFrom(i) => literal(&set.from[*i], &inner, 0)
                        .and_then(|(from, env)| inherited(&env.with(Scope::Set(from)))),
                };
                match value {
                    Some((e, env)) => {
                        next.depth += usize::from(!matches!(attr.value, Value::Expr(_)));
                        self.part(e, &env, &next);
                    }
                    None => {
                        let kind = if next.declares { UseKind::Declares } else { UseKind::Sets };
                        self.found(kind, &next.path, attr.span);
                    }
                }
            }
        }
    }

    /// Looks for what is read, for names, and for other modules in it.
    fn expr<'a>(&mut self, e: &'a Expr, env: &Env<'a>) {
        match &e.kind {
            Kind::Var(_) => self.read(config(e, env, 0), e.span),
            Kind::Int(_) | Kind::Float(_) | Kind::Str(_) | Kind::SearchPath(_) => {}
            Kind::Path(_) | Kind::CurPos => {}
            Kind::Concat { parts, .. } => parts.iter().for_each(|e| self.expr(e, env)),
            Kind::List(all) => {
                let name = |e: &Expr| match &e.kind {
                    Kind::Str(s) => Some(s.clone()),
                    _ => None,
                };
                // One name alone can be anything.
                if let (true, Some(names)) = (all.len() > 1, all.iter().map(name).collect::<Option<Vec<_>>>())
                {
                    self.found(UseKind::Names, &names, e.span);
                }
                all.iter().for_each(|e| self.expr(e, env));
            }
            Kind::Attrs(set) => self.attrs(set, env, &env.inside(set)),
            Kind::Let(set, body) => {
                let inner = env.with(Scope::Set(set));
                self.attrs(set, env, &inner);
                // Such as what the machines of a test have in common.
                for attr in set.attrs.values() {
                    if let Value::Expr(e) = &attr.value {
                        self.module(e, &inner);
                    }
                }
                self.expr(body, &inner);
            }
            Kind::Select(from, path, _) | Kind::HasAttr(from, path) => {
                self.read(member(from, path, env, 0), e.span);
                self.expr(from, env);
                for name in path {
                    if let AttrNameKind::Dynamic(e) = &name.kind {
                        self.expr(e, env);
                    }
                }
                if let Kind::Select(_, _, Some(default)) = &e.kind {
                    self.expr(default, env);
                }
            }
            Kind::Lambda(l) => {
                // Any function that ignores some arguments may be a module.
                if l.formals.as_ref().is_some_and(|f| f.ellipsis) {
                    self.module(e, env);
                }
                let inner = env.with(Scope::Lambda(l));
                let defaults = l.formals.iter().flat_map(|f| &f.list).filter_map(|f| f.default.as_ref());
                defaults.for_each(|e| self.expr(e, &inner));
                self.expr(&l.body, &inner);
            }
            Kind::Call(f, args) => {
                self.expr(f, env);
                let name = function(f);
                for e in args {
                    // `makeMachine { services.a.b = 1; }`, but in what `mkIf`
                    // has, `services` may be that of `systemd`.
                    if !TRANSPARENT.contains(&name) && !PARTS.contains(&name) {
                        self.module(e, env);
                    }
                    self.expr(e, env);
                }
            }
            Kind::With(set, body) => {
                self.expr(set, env);
                self.expr(body, &env.with(Scope::With(set)));
            }
            Kind::Assert(a, b) => {
                self.expr(a, env);
                self.expr(b, env);
            }
            Kind::If(all) => all.iter().for_each(|e| self.expr(e, env)),
            Kind::Bin(_, all) => all.iter().for_each(|e| self.expr(e, env)),
            Kind::Not(e) | Kind::Neg(e) | Kind::Typed(_, e) => self.expr(e, env),
        }
    }

    fn read(&mut self, path: Option<Vec<Name>>, span: Span) {
        if let Some(path) = path {
            self.found(UseKind::Reads, &path, span);
        }
    }

    fn attrs<'a>(&mut self, set: &'a Attrs, outer: &Env<'a>, inner: &Env<'a>) {
        for (name, attr) in &set.attrs {
            match &attr.value {
                Value::Expr(e) => {
                    self.modules(name, e, inner);
                    self.expr(e, inner);
                }
                Value::Inherit => {
                    let from = outer.lookup(name, 0).and_then(|def| def.value);
                    self.read(from.and_then(|(e, env)| config(e, &env, 0)), attr.span);
                }
                Value::InheritFrom(i) => self.read(below(&set.from[*i], name, inner, 0), attr.span),
            }
        }
        set.from.iter().for_each(|e| self.expr(e, inner));
        for (name, value) in &set.dynamic {
            self.expr(name, inner);
            self.expr(value, inner);
        }
    }

    /// The modules that an attribute of this name has.
    fn modules<'a>(&mut self, name: &str, e: &'a Expr, env: &Env<'a>) {
        if ONE.contains(&name) {
            self.module(e, env);
        } else if LIST.contains(&name) {
            let mut all = Vec::new();
            elements(e, &mut all);
            all.iter().for_each(|e| self.module(e, env));
        } else if let (true, Kind::Let(set, body)) = (SET.contains(&name), &e.kind) {
            self.modules(name, body, &env.with(Scope::Set(set)));
        } else if let (true, Kind::Bin(Op::Update, both)) = (SET.contains(&name), &e.kind) {
            both.iter().for_each(|e| self.modules(name, e, env));
        } else if let (true, Some((set, around))) = (SET.contains(&name), literal(e, env, 0)) {
            let inner = around.inside(set);
            let named = set.attrs.values().filter_map(|attr| match &attr.value {
                Value::Expr(e) => Some(e),
                _ => None,
            });
            named.chain(set.dynamic.iter().map(|(_, e)| e)).for_each(|e| self.module(e, &inner));
        }
    }
}

/// What a name or a selection is, if this file says so.
pub(crate) fn value<'a>(e: &'a Expr, env: &Env<'a>) -> Option<(&'a Expr, Env<'a>)> {
    match &e.kind {
        Kind::Var(name) => env.lookup(name, 0)?.value,
        Kind::Select(from, path, _) => select(from, path, env, 0)?.value,
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The uses of `services.a`, such as `sets b; reads c`, `.` being itself.
    fn finds(src: &str, expected: &str) {
        let file = crate::parse(src).unwrap_or_else(|e| panic!("{}: {src}", e.message));
        let show = |u: Use| {
            let kind = format!("{:?}", u.kind).to_lowercase();
            format!("{kind} {}", u.option.get(2).map_or(".", |n| n))
        };
        let found: Vec<String> =
            uses(&file, &["services".into(), "a".into()]).into_iter().map(show).collect();
        assert_eq!(found.join("; "), expected, "{src}");
    }

    #[test]
    fn sets() {
        finds("{ services.a.b = 1; services.c.b = 1; systemd.services.a.b = 1; }", "sets b");
        finds("{ ... }: { config.services = { a = { b.c = 1; d = 2; }; }; }", "sets b; sets d");
        finds("{ lib, ... }: { config = lib.mkIf true { services.a = lib.mkForce { b = 1; }; }; }", "sets b");
        finds(
            "{ config = lib.mkMerge ([ { services.a.b = 1; } ] ++ lib.optional x { services.a.c = 1; }); }",
            "sets b; sets c",
        );
        finds("{ services = { d = 1; } // lib.optionalAttrs x { a.b = 1; }; }", "sets b");
        finds("let common = { services.a.b = 1; }; in { config = common; }", "sets b");
        finds("let s = { a.b = 1; }; services = s; in { inherit services; }", "sets b");
        finds("let all = { services.a.b = 1; }; in { inherit (all) services; }", "sets b");
        finds("let f = x: y: { services.a.b = x; }; in { config = f 1 2; }", "sets b");
        finds("let f = x: { config = f x // f x; services.a.b = 1; }; in f 1", "sets b");
        finds("{ services.a = lib.mapAttrs f x; }", "sets .");
        finds("{ services.a.${x} = 1; }", "sets .");
        finds("{ services.a = { }; }", "sets .");
        finds("{ services.${x}.b = 1; }", "");
        finds("{ services.a.b = if x then 1 else 2; services.ab.c = 1; }", "sets b");
    }

    #[test]
    fn modules_in_other_files() {
        finds("import ./t.nix ({ pkgs, ... }: { nodes.m = { ... }: { services.a.b = 1; }; })", "sets b");
        finds("{ nodes = { m = { services.a.b = 1; }; }; testScript = \"\"; }", "sets b");
        finds("{ containers.x.config = { services.a.b = 1; }; }", "sets b");
        finds("{ specialisation.x.configuration.services.a.b = 1; }", "sets b");
        finds("{ imports = [ ./b.nix { services.a.b = 1; } ]; }", "sets b");
        finds(
            "{ outputs = i: { x = i.n.lib.nixosSystem { modules = [ ({ ... }: { services.a.b = 1; }) ]; }; }; }",
            "sets b",
        );
        finds("{ x = { services.a.b = 1; }; }", "");
        finds("{ x = { pkgs, ... }: { services.a.b = 1; }; }", "sets b");
        finds("let common = user: { services.a.b = user; }; in { x = f common; }", "sets b");
        finds("{ nodes = let f = x: { services.a = x; }; in { m = f { b = 1; }; }; }", "sets .");
        finds("{ nodes = { m = { services.a.b = 1; }; } // more; }", "sets b");
        finds("{ nodes.m = machine { services.a.b = 1; }; }", "sets b");
        finds("{ systemd = lib.mkIf x { services.a.b = 1; }; }", "");
        finds("{ systemd = lib.mkMerge [ { services.a.b = 1; } ]; }", "");
    }

    #[test]
    fn reads() {
        finds("{ config, ... }: { x = config.services.a.b; }", "reads b");
        finds(
            "{ config, ... }: let cfg = config.services.a; in { x = cfg.b; y = cfg.c.d; }",
            "reads b; reads c",
        );
        finds("{ config, ... }: let cfg = config.services.a; in { x = f cfg; }", "reads .");
        finds("{ config, ... }: let inherit (config.services) a; in { x = a.b; }", "reads b");
        finds("{ config, ... }: let inherit (config.services.a) b; in { x = b; }", "reads b");
        finds("{ config, ... }: { x = with config.services; a.b; }", "reads b");
        finds("{ config, lib, ... }: with lib; let s = config.services; in { x = s.a.b or 1; }", "reads b");
        finds("{ config, ... }: let s = { c = config.services.a; }; in { x = s.c.b; }", "reads b");
        finds("{ config, ... }: { x = config ? services.a; y = config.services.a.${z}; }", "reads .");
        finds("{ options, ... }: { x = options.services.a.b.isDefined; }", "reads b");
        finds("{ nodes, ... }: { x = nodes.m.config.services.a.b; }", "reads b");
        finds("{ config, ... }: { x = config.systemd.services.a.b; y = config.services.ab; }", "");
        finds("let config = { services.c.b = 1; }; in config.services.a.b", "");
        finds("let a = a.b.c; config = config.x; in { x = a.services.a; y = config.services.a; }", "");
    }

    #[test]
    fn declares_and_names() {
        finds("{ options.services.a = { b = lib.mkOption { }; }; }", "declares .");
        finds(
            "{ options = { services.a.b = lib.mkOption { }; }; config.services.a.b = 1; }",
            "declares .; sets b",
        );
        finds(
            "{ imports = [ (lib.mkRenamedOptionModule [ \"services\" \"c\" ] [ \"services\" \"a\" \"b\" ]) ]; }",
            "names b",
        );
        finds("{ x = [ \"services\" ]; }", "");
    }
}
