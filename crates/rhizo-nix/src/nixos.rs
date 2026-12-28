//! The options of NixOS, and the types of what modules read and define.
//!
//! In a module, `config.services.nginx` has the values of all options below
//! it, and what the module defines is part of the same tree, but with only the
//! options that it wants to set. Values may also be wrapped in `mkIf` and
//! others, which the checker looks through.

use crate::ast::Name;
use crate::types::{Field, Record, Type};
use std::collections::BTreeMap;
use std::sync::{Arc, LazyLock};

/// A tree of options.
#[derive(Debug, Clone)]
pub enum Options {
    Set(BTreeMap<String, Options>),
    Option {
        ty: OptionType,
        /// Whether readers get something else than what was defined.
        applied: bool,
    },
}

/// The type of an option, as far as we know it.
#[derive(Debug, Clone)]
pub enum OptionType {
    /// Such as `str`, or `any` if it isn't known.
    Simple(String),
    /// One of the types.
    Either(Vec<OptionType>),
    List(Box<OptionType>),
    /// A set of any names.
    Attrs(Box<OptionType>),
    /// Values of the first type become the second.
    Coerced(Box<[OptionType; 2]>),
    /// Strings that are allowed.
    Enum(Vec<String>),
    /// `true` if it may have attributes that are not options.
    Submodule(Box<Options>, bool),
}

/// Evaluating all options takes some seconds, and most files need none.
pub type LazyOptions = Arc<LazyLock<Option<Options>, Box<dyn FnOnce() -> Option<Options> + Send>>>;

/// How a tree is looked at.
#[derive(Clone, Copy)]
struct View {
    /// What modules read, not what they define.
    read: bool,
    /// Whether there may be options of other modules, which nobody knows.
    open: bool,
}

/// The end of the name of a type that is `open`. It isn't shown.
const OPEN: &str = "\0open";
/// What else a submodule or a module can have.
const MODULE: [&str; 5] = ["imports", "disabledModules", "freeformType", "_module", "_file"];

/// The type of `config`, or of what a module defines.
fn root(read: bool, open: bool) -> Type {
    let name = if read { "config" } else { "options" };
    Type::Named(format!("{name}{}", if open { OPEN } else { "" }).into())
}

/// `NixosModule` can use options of modules that nobody knows, and packages
/// of overlays; `NixpkgsModule` is for the modules in nixpkgs.
fn is_open(module: &str) -> Option<bool> {
    match module {
        "NixosModule" => Some(true),
        "NixpkgsModule" => Some(false),
        _ => None,
    }
}

/// The names of the types of modules.
pub(crate) const MODULES: [&str; 2] = ["NixosModule", "NixpkgsModule"];

/// What a module with this type gets as its argument.
pub(crate) fn arguments(module: &str) -> Option<Type> {
    let open = is_open(module)?;
    let named = |n: &str| Type::Named(n.into());
    let fields = [
        ("config", root(true, open)),
        ("lib", named("Lib")),
        ("pkgs", named(if open { "in another set" } else { "Nixpkgs" })),
        ("options", Type::any_record()),
        ("modulesPath", Type::union([Type::Path, Type::Str])),
        ("utils", Type::any_record()),
    ];
    let fields = fields.into_iter().map(|(n, t)| (n.into(), Field::required(t))).collect();
    Some(Type::record(Record { fields, rest: Some(Type::Any) }))
}

/// What a module with this type may have besides options, and the type of the
/// options. If `split`, those are in `config`.
pub(crate) fn definitions(module: &str, split: bool) -> Option<(Record, Option<Type>)> {
    let options = root(false, is_open(module)?);
    let more = ["meta", "key", "_class"];
    let mut fields: BTreeMap<Name, Field> =
        MODULE.iter().chain(&more).map(|n| ((*n).into(), optional(Type::Any))).collect();
    fields.insert("imports".into(), optional(Type::list(Type::Named(module.into()))));
    if !split {
        return Some((Record { fields, rest: None }, Some(options)));
    }
    fields.insert("config".into(), optional(options));
    fields.insert("options".into(), optional(Type::any_record()));
    Some((Record { fields, rest: None }, None))
}

fn optional(ty: Type) -> Field {
    Field { ty, optional: true }
}

/// The set with this name, such as `config.services`, if it is part of a tree.
pub(crate) fn set(options: Option<&LazyOptions>, name: &str) -> Option<Record> {
    let (path, open) = name.strip_suffix(OPEN).map_or((name, false), |path| (path, true));
    let mut path_names = path.split('.');
    let read = match path_names.next()? {
        "config" => true,
        "options" => false,
        _ => return None,
    };
    let anything = Record { fields: BTreeMap::new(), rest: Some(Type::Any) };
    let Some(mut at) = options.and_then(|o| o.as_ref().as_ref()) else { return Some(anything) };
    for name in path_names {
        let Options::Set(set) = at else { return None };
        at = set.get(name)?;
    }
    let Options::Set(set) = at else { return None };
    let view = View { read, open };
    let field = |(name, option): (&String, &Options)| {
        let ty = match option {
            Options::Set(_) if name.contains('.') => Type::Any,
            Options::Set(_) => Type::Named(format!("{path}.{name}{}", if open { OPEN } else { "" }).into()),
            Options::Option { .. } => view.option(option, false),
        };
        (name.as_str().into(), Field { ty, optional: !read })
    };
    let mut fields: BTreeMap<Name, Field> = set.iter().map(field).collect();
    if path == "config" || path == "options" {
        fields.insert("_module".into(), optional(Type::Any));
    }
    Some(Record { fields, rest: open.then_some(Type::Any) })
}

impl View {
    /// Of options in a submodule. Those have no names of their own.
    /// If `free`, there can be other attributes at any depth.
    fn option(self, options: &Options, free: bool) -> Type {
        match options {
            Options::Option { applied: true, .. } if self.read => Type::Any,
            Options::Option { ty, .. } => self.ty(ty),
            Options::Set(set) => Type::record(self.record(set, free)),
        }
    }

    fn record(self, set: &BTreeMap<String, Options>, free: bool) -> Record {
        let field = |(name, option): (&String, &Options)| {
            (name.as_str().into(), Field { ty: self.option(option, free), optional: !self.read })
        };
        let rest = (self.open || free).then_some(Type::Any);
        Record { fields: set.iter().map(field).collect(), rest }
    }

    fn ty(self, ty: &OptionType) -> Type {
        match ty {
            OptionType::Simple(name) => match name.as_str() {
                "str" => Type::Str,
                "bool" => Type::Bool,
                "int" => Type::Int,
                "float" => Type::Float,
                "null" => Type::Null,
                "path" => Type::union([Type::Path, Type::Str, Type::Named("Drv".into())]),
                "drv" if self.read => Type::Named("Drv".into()),
                "drv" => Type::union([Type::Named("Drv".into()), Type::Str, Type::Path]),
                "set" => Type::any_record(),
                "nixos" if !self.read => Type::Named("NixosModule".into()),
                _ => Type::Any,
            },
            OptionType::Either(types) => Type::union(types.iter().map(|t| self.ty(t))),
            OptionType::List(t) => Type::list(self.ty(t)),
            OptionType::Attrs(t) => Type::record(Record { fields: BTreeMap::new(), rest: Some(self.ty(t)) }),
            OptionType::Coerced(types) if self.read => self.ty(&types[1]),
            OptionType::Coerced(types) => Type::union([self.ty(&types[0]), self.ty(&types[1])]),
            OptionType::Enum(values) => Type::union(values.iter().map(|v| Type::Text(v.as_str().into()))),
            OptionType::Submodule(options, free) => {
                let Options::Set(set) = &**options else { return Type::Any };
                let mut record = self.record(set, *free);
                if self.read {
                    return Type::record(record);
                }
                if record.rest.is_none() {
                    for name in MODULE.iter().chain(&["config", "options"]) {
                        record.fields.entry((*name).into()).or_insert_with(|| optional(Type::Any));
                    }
                }
                // A submodule can also be a function, or a file with one.
                Type::union([Type::record(record), Type::fun(Type::Any, Type::Any), Type::Path])
            }
        }
    }
}
