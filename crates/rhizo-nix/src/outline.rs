//! What a module of NixOS says about itself, without evaluating it: its
//! options, and whether somebody maintains it.

use crate::File;
use crate::ast::{Expr, Kind, Name, Op, Value};
use crate::scope::{Env, Scope};
use crate::uses::{DEEP, TRANSPARENT, elements, function, value};

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Outline {
    /// It lists maintainers or teams, or takes them from somewhere.
    pub maintained: bool,
    /// The names of its options, as far as they are written there: of
    /// `options.services.${x}.a`, only `services`.
    pub options: Vec<Vec<String>>,
}

pub fn outline(file: &File) -> Outline {
    let mut outline = Outline::default();
    outline.part(&file.root, &Env::default(), At::Module, 0);
    outline.options.sort();
    outline.options.dedup();
    outline
}

/// Where in a module something is.
#[derive(Clone, Copy)]
enum At<'p> {
    Module,
    Meta,
    Options(&'p [Name]),
}

impl Outline {
    fn part<'a>(&mut self, e: &'a Expr, env: &Env<'a>, at: At, depth: usize) {
        match &e.kind {
            _ if depth > DEEP => {}
            Kind::Typed(_, e) | Kind::Assert(_, e) => self.part(e, env, at, depth),
            Kind::Let(set, body) => self.part(body, &env.with(Scope::Set(set)), at, depth),
            Kind::With(set, body) => self.part(body, &env.with(Scope::With(set)), at, depth),
            Kind::If(all) => all[1..].iter().for_each(|e| self.part(e, env, at, depth)),
            Kind::Bin(Op::Update, both) => both.iter().for_each(|e| self.part(e, env, at, depth)),
            Kind::Lambda(l) if matches!(at, At::Module) => {
                self.part(&l.body, &env.with(Scope::Lambda(l)), at, depth);
            }
            Kind::Call(f, args) if function(f) == "mkMerge" => {
                let mut all = Vec::new();
                args.iter().for_each(|e| elements(e, &mut all));
                all.iter().for_each(|e| self.part(e, env, at, depth));
            }
            Kind::Call(f, args) if TRANSPARENT.contains(&function(f)) => {
                args.last().iter().for_each(|e| self.part(e, env, at, depth));
            }
            Kind::Attrs(set) => {
                let inner = env.inside(set);
                for (name, attr) in &set.attrs {
                    let value = match &attr.value {
                        Value::Expr(e) => Some((e, inner.clone())),
                        Value::Inherit => env.lookup(name, 0).and_then(|def| def.value),
                        Value::InheritFrom(_) => None,
                    };
                    self.attr(name, value, at, depth);
                }
                if !set.dynamic.is_empty() {
                    self.option(at);
                }
            }
            Kind::Var(_) | Kind::Select(..) => match value(e, env) {
                Some((e, env)) => self.part(e, &env, at, depth + 1),
                None => self.option(at),
            },
            _ => self.option(at),
        }
    }

    fn attr<'a>(&mut self, name: &Name, value: Option<(&'a Expr, Env<'a>)>, at: At, depth: usize) {
        let mut part = |at| match &value {
            Some((e, env)) => self.part(e, env, at, depth),
            None => self.option(at),
        };
        match (at, &**name) {
            (At::Module, "options") => part(At::Options(&[])),
            (At::Module, "meta") => part(At::Meta),
            (At::Module, "config") => part(At::Module),
            (At::Module, _) => {}
            (At::Meta, "maintainers" | "teams") => {
                self.maintained |= value.is_none_or(|(e, _)| !is_empty(e));
            }
            (At::Meta, _) => {}
            (At::Options(path), _) => part(At::Options(&[path, std::slice::from_ref(name)].concat())),
        }
    }

    /// What is at this name is an option, or we can't say what is in it.
    fn option(&mut self, at: At) {
        if let At::Options(path @ [_, ..]) = at {
            self.options.push(path.iter().map(|name| name.to_string()).collect());
        }
    }
}

/// `[ ]`, also as `with lib.maintainers; [ ]`.
fn is_empty(e: &Expr) -> bool {
    match &e.kind {
        Kind::Typed(_, e) | Kind::With(_, e) => is_empty(e),
        Kind::List(list) => list.is_empty(),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn says(src: &str, maintained: bool, options: &str) {
        let file = crate::parse(src).unwrap_or_else(|e| panic!("{}: {src}", e.message));
        let found = outline(&file);
        let names: Vec<String> = found.options.iter().map(|o| o.join(".")).collect();
        assert_eq!((found.maintained, names.join(" ").as_str()), (maintained, options), "{src}");
    }

    #[test]
    fn modules() {
        says(
            "{ lib, ... }: { options.a = { b = lib.mkOption { x = 1; }; c.d = f 1; }; }",
            false,
            "a.b a.c.d",
        );
        says("{ options = with lib; { a = mkOption { }; }; config.meta.maintainers = [ x ]; }", true, "a");
        says("{ meta.maintainers = with lib.maintainers; [ ]; options.a.b = f; }", false, "a.b");
        says("{ meta = { inherit (pkgs.a.meta) maintainers; }; }", true, "");
        says("{ meta.teams = [ lib.teams.a ]; }", true, "");
        says("{ meta.doc = ./a.md; config.services.a = 1; }", false, "");
        says("let o = { b = f 1; }; in { options.a = o // { c = f 2; } // x.y; }", false, "a a.b a.c");
        says("{ options.a.${x}.b = f; }", false, "a");
        says("{ options.a = lib.optionalAttrs x { b = f; }; }", false, "a.b");
        says("lib.mkMerge [ { options.a = f; } { meta.maintainers = [ x ]; } ]", true, "a");
        says("let o = o; in { options.a = o; }", false, "");
        says("[ ]", false, "");
    }
}
