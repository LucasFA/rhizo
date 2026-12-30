//! The types of what is there before any file: Nix's builtins, and nixpkgs.
//!
//! `nixpkgs.types` gives types to what is used most. The names of the rest
//! come from the nixpkgs in question, so that misspelt ones are noticed.

use crate::Span;
use crate::ast::Name;
use crate::nixos::{self, LazyOptions};
use crate::types::{Field, Record, Type, parse_comment};
use std::collections::BTreeMap;
use std::sync::Arc;

/// What kind of value something is, and for a set also what is in it.
#[derive(Debug, Clone)]
pub enum Shape {
    /// `error` if it can't be evaluated, `any` if nobody looked, or else what
    /// `builtins.typeOf` says.
    Kind(String),
    /// A package's attributes, without those that all packages may have.
    /// Outputs start with `^`.
    Package(Vec<String>),
    /// The names in a set, one per line, where nobody looked at the values.
    Names(Arc<str>),
    Set(BTreeMap<String, Shape>),
}

/// The names in a version of nixpkgs.
#[derive(Debug, Clone)]
pub struct Names {
    pub pkgs: Shape,
    /// The sets of [`nested`], by where they are.
    pub nested: BTreeMap<String, Shape>,
    pub lib: Shape,
    pub stdenv: Shape,
    /// Attributes that all packages may have.
    pub common: Vec<String>,
    /// Of NixOS.
    pub options: Option<LazyOptions>,
}

/// What is known about a package.
#[derive(Debug, Clone, Default)]
struct Package {
    own: Vec<String>,
    /// From `nixpkgs.types`.
    typed: Record,
}

/// What is known about packages and sets of them. A set such as
/// `python3Packages` has so many names that its type is only made when a file
/// uses it.
#[derive(Debug, Clone, Default)]
struct Known {
    packages: BTreeMap<Name, Package>,
    /// By the name of their type, `pkgs.python3Packages`.
    sets: BTreeMap<Name, (Arc<str>, Record)>,
}

/// The types of the sets that functions such as `python3.withPackages` give
/// to their argument, and those whose `callPackage` nixpkgs uses for the files
/// in some directory.
const SETS: [(&str, &str); 25] = [
    ("PythonPackages", "pkgs.python3Packages"),
    ("HaskellPackages", "pkgs.haskellPackages"),
    ("PerlPackages", "pkgs.perlPackages"),
    ("EmacsPackages", "pkgs.emacsPackages"),
    ("RPackages", "pkgs.rPackages"),
    ("OcamlPackages", "pkgs.ocamlPackages"),
    ("KdePackages", "pkgs.kdePackages"),
    ("CoqPackages", "pkgs.coqPackages"),
    ("RocqPackages", "pkgs.rocqPackages"),
    ("OctavePackages", "pkgs.octavePackages"),
    ("KodiPackages", "pkgs.kodiPackages"),
    ("TclPackages", "pkgs.tclPackages"),
    ("FishPackages", "pkgs.fishPlugins"),
    ("LibretroPackages", "pkgs.libretro"),
    ("YaziPackages", "pkgs.yaziPlugins"),
    ("MpvPackages", "pkgs.mpvScripts"),
    ("HomeAssistantPackages", "pkgs.home-assistant.python3Packages"),
    ("NetboxPackages", "pkgs.netbox.python.pkgs"),
    ("PretixPackages", "pkgs.pretix.python.pkgs"),
    ("NixComponents", "pkgs.nixVersions.nixComponents_git"),
    ("FreebsdPackages", "pkgs.freebsd"),
    ("NetbsdPackages", "pkgs.netbsd"),
    ("OpenbsdPackages", "pkgs.openbsd"),
    ("CudaPackages", "pkgs.cudaPackages"),
    ("ArrayUtilities", "pkgs.arrayUtilities"),
];

/// Where nixpkgs has the sets that are inside of something else.
pub fn nested() -> impl Iterator<Item = &'static str> {
    SETS.iter().filter_map(|(_, set)| set.strip_prefix("pkgs.")).filter(|set| set.contains('.'))
}

/// The type of what a set's `callPackage` gives to a file is named by this and
/// the set.
const SCOPE: &str = "in ";

/// Whether a type is what `callPackage` gives to a file: only what the file
/// asks for.
pub(crate) fn is_scope(name: &str) -> bool {
    name == "Nixpkgs" || name.starts_with(SCOPE)
}

fn called_in(scope: &str) -> Type {
    Type::fun(Type::Named(scope.into()), Type::Any)
}

#[derive(Debug, Clone)]
pub struct Prelude {
    known: Known,
    common: Vec<Name>,
    options: Option<LazyOptions>,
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
    fn to_type(&self, name: &str) -> Type {
        match self {
            Shape::Set(attrs) => Type::record(Record { fields: fields(attrs), rest: None }),
            Shape::Package(_) => Type::Package(name.into()),
            Shape::Names(_) => Type::Named(format!("pkgs.{name}").into()),
            Shape::Kind(kind) => match kind.as_str() {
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
    attrs.iter().map(|(n, s)| (n.as_str().into(), Field::required(s.to_type(n)))).collect()
}

/// Of a type in `nixpkgs.types`, where `&` only uses types above it.
fn settle(ty: &Type, aliases: &BTreeMap<Name, Type>) -> Type {
    ty.settle(aliases).unwrap_or_else(|t| panic!("nixpkgs.types: {t} is not a set"))
}

/// Whether there is only a version, or nothing, between `start` and `end`.
fn is_version_of(name: &str, start: &str, end: &str) -> bool {
    let version = name.strip_prefix(start).and_then(|n| n.strip_suffix(end));
    version.is_some_and(|v| v.bytes().all(|b| b.is_ascii_digit() || b == b'_'))
}

/// Gives the attribute at `path` a type.
fn set(record: &mut Record, known: &mut Known, path: &[&str], ty: Type) {
    let [name, rest @ ..] = path else { return };
    let field = record.fields.entry((*name).into()).or_insert(Field::required(Type::Never));
    if rest.is_empty() {
        field.ty = ty;
        return;
    }
    let mut inner = match &field.ty {
        Type::Record(r) => (**r).clone(),
        Type::Package(p) => {
            let mut package = known.packages.remove(p).unwrap_or_default();
            set(&mut package.typed, known, rest, ty);
            known.packages.insert(p.clone(), package);
            return;
        }
        Type::Named(n) if known.sets.contains_key(n) => {
            let (names, mut typed) = known.sets.remove(n).expect("it is there");
            set(&mut typed, known, rest, ty);
            known.sets.insert(n.clone(), (names, typed));
            return;
        }
        _ => Record { rest: Some(Type::Any), ..Record::default() },
    };
    set(&mut inner, known, rest, ty);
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

    /// The attributes of a package.
    pub(crate) fn package(&self, name: &Name) -> Record {
        let mut r = match self.aliases.get("Drv") {
            Some(Type::Record(r)) => (**r).clone(),
            _ => Record::default(),
        };
        r.rest = None;
        let any = Field::required(Type::Any);
        for name in &self.common {
            r.fields.entry(name.clone()).or_insert_with(|| any.clone());
        }
        let Some(package) = self.known.packages.get(name) else { return r };
        for name in &package.own {
            match name.strip_prefix('^') {
                Some(output) => {
                    r.fields.insert(output.into(), Field::required(Type::Named("Drv".into())));
                }
                None => {
                    r.fields.entry(name.as_str().into()).or_insert_with(|| any.clone());
                }
            }
        }
        r.fields.extend(package.typed.fields.clone());
        r
    }

    /// The type of a set in nixpkgs, by the name of the type.
    pub(crate) fn set(&self, name: &Name) -> Option<Record> {
        if let Some(set) = name.strip_prefix(SCOPE) {
            return self.scope(set);
        }
        if let Some(set) = nixos::set(self.options.as_ref(), name) {
            return Some(set);
        }
        let (names, typed) = self.known.sets.get(name)?;
        let any = Field::required(Type::Any);
        let mut fields: BTreeMap<Name, Field> = names.lines().map(|n| (n.into(), any.clone())).collect();
        fields.extend(typed.fields.clone());
        Some(Record { fields, rest: None })
    }

    /// What the `callPackage` of a set gives: what is in the set, or else in
    /// nixpkgs. If the set isn't known, neither are names that nixpkgs lacks,
    /// nor packages that it has, since the set may have others of that name.
    fn scope(&self, set: &str) -> Option<Record> {
        let Some(Type::Record(pkgs)) = self.aliases.get("Nixpkgs") else { return None };
        let mut all = (**pkgs).clone();
        if let Some(inner) = self.set(&set.into()) {
            all.fields.extend(inner.fields);
            return Some(all);
        }
        for f in all.fields.values_mut() {
            let typed = |p| self.known.packages.get(p).is_some_and(|p| !p.typed.fields.is_empty());
            if matches!(&f.ty, Type::Package(p) if !typed(p)) {
                f.ty = Type::Any;
            }
        }
        all.fields.insert("callPackage".into(), Field::required(Type::Any));
        all.rest = Some(Type::Any);
        Some(all)
    }

    /// Without the names in nixpkgs, only what `nixpkgs.types` has is checked.
    pub fn new(names: Option<&Names>) -> Prelude {
        let open = |shape: Option<&Shape>| match shape {
            Some(Shape::Set(attrs)) => Record { fields: fields(attrs), rest: None },
            _ => Record { fields: BTreeMap::new(), rest: Some(Type::Any) },
        };
        let mut known = Known::default();
        if let Some(Names { pkgs: Shape::Set(pkgs), .. }) = names {
            for (name, shape) in pkgs {
                match shape {
                    Shape::Package(own) => {
                        let package = Package { own: own.clone(), typed: Record::default() };
                        known.packages.insert(name.as_str().into(), package);
                    }
                    Shape::Names(names) => {
                        let set = (names.clone(), Record::default());
                        known.sets.insert(format!("pkgs.{name}").into(), set);
                    }
                    _ => {}
                }
            }
        }
        for (name, shape) in names.iter().flat_map(|n| &n.nested) {
            if let Shape::Names(names) = shape {
                known.sets.insert(format!("pkgs.{name}").into(), (names.clone(), Record::default()));
            }
        }
        let mut roots = BTreeMap::from([
            ("lib", open(names.map(|n| &n.lib))),
            ("stdenv", open(names.map(|n| &n.stdenv))),
            ("pkgs", open(names.map(|n| &n.pkgs))),
        ]);
        roots.insert("builtins", Record::default());
        let mut aliases: BTreeMap<Name, Type> = BTreeMap::new();
        for (name, set) in SETS {
            let is_known = known.sets.contains_key(set);
            let ty = if is_known { Type::Named(set.into()) } else { Type::any_record() };
            aliases.insert(name.into(), ty);
            // `PythonPackage` is a file for the `callPackage` of `python3Packages`.
            let package = match name.strip_suffix("ies") {
                Some(name) => format!("{name}y"),
                None => name.strip_suffix('s').expect("a plural").to_owned(),
            };
            aliases.insert(package.into(), called_in(&format!("{SCOPE}{set}")));
        }
        aliases.insert("Package".into(), called_in("Nixpkgs"));
        // The checker knows more about these.
        aliases.extend(nixos::MODULES.map(|name| (name.into(), Type::Any)));
        aliases.insert("ScopePackage".into(), called_in(&format!("{SCOPE}another set")));
        // Types with `&` of a type that isn't there yet, such as `Lib`.
        let mut later = Vec::new();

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
                    match ty.settle(&aliases) {
                        Ok(ty) => drop(aliases.insert(name, ty)),
                        Err(_) => later.push((name, ty)),
                    }
                }
                continue;
            }
            let (path, ty) = done.split_once(" : ").expect("a name and a type");
            let ty = settle(&parse(ty).ty.expect("a type"), &aliases);
            let mut path: Vec<_> = path.split('.').collect();
            let root = roots.get_mut(path[0]).expect("a known root");
            // Something that this nixpkgs doesn't have stays an error.
            let names: Vec<Name> = match path[1].split_once('*') {
                Some((start, end)) => {
                    let known = root.fields.keys().filter(|n| is_version_of(n, start, end));
                    known
                        .cloned()
                        .chain(root.rest.is_some().then(|| format!("{start}{end}").into()))
                        .collect()
                }
                None if root.rest.is_some() || path[0] == "builtins" => vec![path[1].into()],
                None => root.fields.get_key_value(path[1]).map(|(n, _)| n.clone()).into_iter().collect(),
            };
            for name in &names {
                path[1] = name;
                set(root, &mut known, &path[1..], ty.clone());
            }
        }

        // The other sets for Python have the same builders.
        let python = known.sets.get("pkgs.python3Packages").map(|(_, typed)| typed.clone());
        for name in nested() {
            let set = known.sets.get_mut(format!("pkgs.{name}").as_str());
            if let (Some((names, typed)), Some(python)) = (set, &python)
                && names.lines().any(|n| n == "buildPythonPackage")
            {
                *typed = python.clone();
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
        for (name, ty) in later {
            let ty = settle(&ty, &aliases);
            aliases.insert(name, ty);
        }
        let common = names.iter().flat_map(|n| &n.common).map(|n| n.as_str().into()).collect();
        let options = names.and_then(|n| n.options.clone());
        Prelude { known, common, options, globals, aliases }
    }
}
