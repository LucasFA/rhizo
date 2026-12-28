//! The types of what is there before any file: Nix's builtins, and nixpkgs.
//!
//! `nixpkgs.types` gives types to what is used most. The names of the rest
//! come from the nixpkgs in question, so that misspelt ones are noticed.

use crate::Span;
use crate::ast::Name;
use crate::types::{Field, Record, Type, parse_comment};
use std::collections::BTreeMap;

/// What kind of value something is, and for a set also what is in it.
#[derive(Debug, Clone)]
pub enum Shape {
    /// `drv` for a package, `error` if it can't be evaluated, `any` if nobody
    /// looked, or else what `builtins.typeOf` says.
    Kind(String),
    Set(BTreeMap<String, Shape>),
}

#[derive(Debug, Clone)]
pub struct Prelude {
    pub(crate) globals: BTreeMap<Name, Type>,
    pub(crate) aliases: BTreeMap<Name, Type>,
}

const TYPES: &str = include_str!("nixpkgs.types");

/// The builtins that can be used without `builtins.`. The others can too, but
/// with `__` before their name.
const GLOBALS: [&str; 22] = [
    "abort",
    "baseNameOf",
    "break",
    "derivation",
    "derivationStrict",
    "dirOf",
    "false",
    "fetchGit",
    "fetchMercurial",
    "fetchTarball",
    "fetchTree",
    "fromTOML",
    "import",
    "isNull",
    "map",
    "null",
    "placeholder",
    "removeAttrs",
    "scopedImport",
    "throw",
    "toString",
    "true",
];

impl Shape {
    fn to_type(&self) -> Type {
        match self {
            Shape::Set(attrs) => Type::record(Record { fields: fields(attrs), rest: None }),
            Shape::Kind(kind) => match kind.as_str() {
                "drv" => Type::Named("Drv".into()),
                "bool" => Type::Bool,
                "int" => Type::Int,
                "float" => Type::Float,
                "string" => Type::Str,
                "path" => Type::Path,
                "list" => Type::list(Type::Any),
                _ => Type::Any,
            },
        }
    }
}

fn fields(attrs: &BTreeMap<String, Shape>) -> BTreeMap<Name, Field> {
    attrs.iter().map(|(n, s)| (n.as_str().into(), Field::required(s.to_type()))).collect()
}

/// Of a type in `nixpkgs.types`, where `&` only uses types above it.
fn settle(ty: &Type, aliases: &BTreeMap<Name, Type>) -> Type {
    ty.settle(aliases).unwrap_or_else(|t| panic!("nixpkgs.types: {t} is not a set"))
}

/// Gives the attribute at `path` a type.
fn set(record: &mut Record, path: &[&str], ty: Type) {
    let [name, rest @ ..] = path else { return };
    let field = record.fields.entry((*name).into()).or_insert(Field::required(Type::Never));
    if rest.is_empty() {
        field.ty = ty;
        return;
    }
    let mut inner = match &field.ty {
        Type::Record(r) => (**r).clone(),
        _ => Record { rest: Some(Type::Any), ..Record::default() },
    };
    set(&mut inner, rest, ty);
    field.ty = Type::record(inner);
}

impl Prelude {
    /// A type that only uses the types that are there before any file.
    pub(crate) fn parse(&self, ty: &str) -> Result<Type, String> {
        let c = parse_comment(ty, Span::new(0, ty.len())).map_err(|e| format!("{ty:?}: {}", e.message))?;
        match c.uses.iter().find(|(n, _)| !self.aliases.contains_key(n)) {
            Some((name, _)) => Err(format!("{ty:?}: there is no type {name}")),
            None => {
                let t = c.ty.ok_or_else(|| format!("{ty:?} is not a type"))?;
                t.settle(&self.aliases).map_err(|t| format!("{ty:?}: {t} is not a set"))
            }
        }
    }

    /// `nixpkgs` has the attributes `pkgs`, `lib` and `stdenv`. Without it,
    /// attributes that `nixpkgs.types` doesn't have are not checked.
    pub fn new(nixpkgs: Option<&BTreeMap<String, Shape>>) -> Prelude {
        let open = |name: &str| match nixpkgs.and_then(|n| n.get(name)) {
            Some(Shape::Set(attrs)) => Record { fields: fields(attrs), rest: None },
            _ => Record { fields: BTreeMap::new(), rest: Some(Type::Any) },
        };
        let mut roots: BTreeMap<&str, Record> = ["lib", "stdenv", "pkgs"].map(|n| (n, open(n))).into();
        roots.insert("builtins", Record::default());
        let mut aliases = BTreeMap::new();

        // Each line has a type; indented ones continue it.
        let mut item = String::new();
        for line in TYPES.lines().filter(|l| !l.starts_with('#')).chain([""]) {
            if line.starts_with(' ') {
                item.push('\n');
                item.push_str(line);
                continue;
            }
            let done = std::mem::replace(&mut item, line.to_owned());
            if done.is_empty() {
                continue;
            }
            let parse = |s: &str| {
                parse_comment(s, Span::new(0, s.len()))
                    .unwrap_or_else(|e| panic!("nixpkgs.types: {s}: {}", e.message))
            };
            if done.starts_with("type ") {
                for (name, _, ty) in parse(&done).aliases {
                    let ty = settle(&ty, &aliases);
                    aliases.insert(name, ty);
                }
                continue;
            }
            let (path, ty) = done.split_once(" : ").expect("a name and a type");
            let ty = settle(&parse(ty).ty.expect("a type"), &aliases);
            let path: Vec<_> = path.split('.').collect();
            let root = roots.get_mut(path[0]).expect("a known root");
            // Something that this nixpkgs doesn't have stays an error.
            if root.rest.is_some() || path[0] == "builtins" || root.fields.contains_key(path[1]) {
                set(root, &path[1..], ty);
            }
        }

        let mut take = |name: &str| roots.remove(name).expect("a root");
        let builtins = take("builtins");
        let mut globals: BTreeMap<Name, Type> = BTreeMap::new();
        for (name, f) in &builtins.fields {
            let global = GLOBALS.contains(&&**name);
            globals.insert(if global { name.clone() } else { format!("__{name}").into() }, f.ty.clone());
        }
        let mut inner = builtins.clone();
        inner.fields.insert("builtins".into(), Field::required(Type::record(builtins)));
        globals.insert("builtins".into(), Type::record(inner));

        let mut stdenv = take("stdenv");
        if let Some(rest) = aliases.get("Drv").and_then(|d| match d {
            Type::Record(r) => Some(r.clone()),
            _ => None,
        }) {
            for (name, f) in &rest.fields {
                stdenv.fields.entry(name.clone()).or_insert_with(|| f.clone());
            }
        }
        let mut pkgs = take("pkgs");
        aliases.insert("Lib".into(), Type::record(take("lib")));
        aliases.insert("Stdenv".into(), Type::record(stdenv));
        for (name, ty) in [("lib", "Lib"), ("stdenv", "Stdenv"), ("pkgs", "Nixpkgs")] {
            pkgs.fields.insert(name.into(), Field::required(Type::Named(ty.into())));
        }
        aliases.insert("Nixpkgs".into(), Type::record(pkgs));
        aliases.insert("Package".into(), Type::fun(Type::Named("Nixpkgs".into()), Type::Any));
        Prelude { globals, aliases }
    }
}
