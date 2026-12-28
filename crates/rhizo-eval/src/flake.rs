//! Flakes, from a source and its lock file, and `builtins.fetchTree` with a
//! reference that is locked. What it takes to get a source is up to
//! [`Fetch`]; where it would be in the store follows from its NAR hash.

use crate::store::context;
use crate::value::{Attr, CtxElem, Sym, Value};
use crate::{Error, Eval, Pos, R};
use rhizo_core::flake_lock::{self, InputRef, LockFile};
use rhizo_core::flake_ref::{self, Attrs};
use rhizo_core::json::Json;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Gives the directory (or file) that a locked reference means, having
/// checked its NAR hash.
pub type Fetch = Arc<dyn Fn(&Attrs) -> Result<PathBuf, String> + Send + Sync>;

/// The source that has the flake to evaluate.
#[derive(Debug, Clone)]
pub struct Source {
    /// Where it is, or would be, in the store.
    pub store_path: String,
    /// Where it is now.
    pub path: PathBuf,
    /// Its locked reference, or as much of it as there is.
    pub locked: Attrs,
}

impl Eval {
    /// The value of the flake in the directory `dir` of `source`, with the
    /// text of its `flake.lock`, if it has one.
    pub fn flake(&self, source: &Source, dir: &str, lock: Option<&str>) -> R {
        let lock = lock.unwrap_or(r#"{ "nodes": { "root": { } }, "root": "root", "version": 7 }"#);
        let lock = LockFile::parse(lock).map_err(lock_error)?;
        self.add_origin(&source.store_path, &source.path);
        let file = if dir.is_empty() { "flake.nix" } else { &format!("{dir}/flake.nix") };
        self.check_lock(&format!("{}/{file}", source.store_path), &lock)?;
        let nodes = self.nodes(&lock)?;
        let call = self.eval_own(include_str!("call-flake.nix"))?;
        let args = Value::set([
            ("nodes", nodes),
            ("root", Value::str(&lock.root)),
            ("rootInfo", info(&source.store_path, &source.locked)),
            ("rootDir", Value::str(dir)),
            ("fetch", Value::Builtin(&crate::builtins::FETCH_TREE)),
        ]);
        self.call(call, &[args], Pos::NONE)
    }

    /// Whether the lock file is for the inputs that `flake.nix` has. Nix
    /// would lock those that are new or have changed.
    fn check_lock(&self, file: &str, lock: &LockFile) -> R<()> {
        let flake = self.import(file)?;
        let flake = self.force_attrs(&flake, Pos::NONE)?;
        let get = |name: &str| flake.get(Sym::new(name)).map(|v| self.force(v)).transpose();
        let inputs = get("inputs")?.map(|v| self.force_attrs(&v, Pos::NONE)).transpose()?;
        let mut declared = BTreeMap::new();
        for a in inputs.iter().flat_map(|set| set.iter()) {
            declared.insert(a.name.name(), Some(&a.value));
        }
        // Without a declaration, an argument is a name of the registry.
        if let Some(Value::Lambda(f)) = get("outputs")? {
            let formals = f.code.formals.iter().flat_map(|formals| &formals.list);
            for name in formals.map(|(name, ..)| name.name()).filter(|name| *name != "self") {
                declared.entry(name).or_default();
            }
        }
        let root = &lock.nodes[&lock.root].inputs;
        if let Some(name) = root.keys().find(|name| !declared.contains_key(&***name)) {
            return Err(stale(&format!("input '{name}' is not in flake.nix")));
        }
        for (name, v) in declared {
            let Some(locked) = root.get(name) else {
                return Err(stale(&format!("input '{name}' is not in flake.lock")));
            };
            self.check_input(lock, name, v, locked, true)?;
        }
        Ok(())
    }

    /// For inputs of inputs, only what is said about them has to agree.
    fn check_input(
        &self,
        lock: &LockFile,
        name: &str,
        v: Option<&Value>,
        locked: &InputRef,
        top: bool,
    ) -> R<()> {
        let (mut attrs, mut follows, mut is_flake, mut inputs) = (Vec::new(), None, true, None);
        for a in v.map(|v| self.force_attrs(v, Pos::NONE)).transpose()?.iter().flat_map(|set| set.iter()) {
            match a.name.name() {
                "follows" => follows = Some(self.force_plain(&a.value)?),
                "flake" => is_flake = self.force_bool(&a.value)?,
                "inputs" => inputs = Some(self.force_attrs(&a.value, Pos::NONE)?),
                // A path in the flake; what it is relative to is not known here.
                "url" if matches!(self.force(&a.value)?, Value::Path(_)) => return Ok(()),
                _ => attrs.push(Attr { name: a.name, pos: a.pos, value: a.value.clone() }),
            }
        }
        let node = match locked {
            InputRef::Node(node) => lock.nodes.get(node),
            InputRef::Follows(_) => None,
        };
        let (wanted, found) = if let Some(follows) = follows {
            let path = |s: &str| s.split('/').filter(|part| !part.is_empty()).collect::<Vec<_>>().join("/");
            let found = match locked {
                InputRef::Follows(path) => format!("follows '{}'", path.join("/")),
                InputRef::Node(_) => "does not follow anything".to_owned(),
            };
            (format!("follows '{}'", path(&follows)), found)
        } else if attrs.is_empty() && !top {
            (String::new(), String::new())
        } else {
            let attrs = Value::attrs(attrs);
            let mut attrs = self.fetch_attrs(&attrs)?;
            if attrs.is_empty() {
                attrs = Attrs::from(
                    [("type", "indirect"), ("id", name)].map(|(k, v)| (k.into(), Json::String(v.into()))),
                );
            } else if !attrs.contains_key("type") {
                let url = attrs.get("url").and_then(Json::as_str).unwrap_or_default();
                attrs = flake_ref::parse(url, is_flake).map_err(Error::new)?;
            }
            let show = |attrs: &Attrs| {
                flake_ref::to_url(attrs).unwrap_or_else(|| Json::Object(attrs.clone()).dump())
            };
            let original = node.and_then(|node| node.original.as_ref());
            (
                format!("is {}", show(&attrs)),
                original.map_or("follows another".into(), |o| format!("is {}", show(o))),
            )
        };
        if wanted != found {
            return Err(stale(&format!("input '{name}' {wanted}, but in flake.lock it {found}")));
        }
        for a in inputs.iter().flat_map(|set| set.iter()) {
            let input = a.name.name();
            if let Some(locked) = node.and_then(|node| node.inputs.get(input)) {
                self.check_input(lock, &format!("{name}/{input}"), Some(&a.value), locked, false)?;
            }
        }
        Ok(())
    }

    fn nodes(&self, lock: &LockFile) -> R {
        let text = |s: &str| Json::String(s.to_owned());
        let mut nodes = BTreeMap::new();
        for (name, node) in &lock.nodes {
            let mut inputs = BTreeMap::new();
            for (input, target) in &node.inputs {
                let target = lock.target(target).map_err(lock_error)?;
                inputs.insert(input.clone(), target.map_or(Json::Null, text));
            }
            let parent =
                node.parent.as_ref().map(|path| lock.resolve(path)).transpose().map_err(lock_error)?;
            let node = BTreeMap::from([
                ("inputs".to_owned(), Json::Object(inputs)),
                ("locked".to_owned(), Json::Object(node.locked.clone().unwrap_or_default())),
                ("flake".to_owned(), Json::Bool(node.flake)),
                ("parent".to_owned(), parent.flatten().map_or(Json::Null, text)),
            ]);
            nodes.insert(name.clone(), Json::Object(node));
        }
        crate::convert::from_json(&Json::Object(nodes))
    }

    /// The attributes of a flake reference that a program gives.
    pub fn fetch_attrs(&self, v: &Value) -> R<Attrs> {
        let set = self.force_attrs(v, Pos::NONE)?;
        let mut attrs = Attrs::new();
        for a in set.iter() {
            let v = match self.force(&a.value)? {
                Value::Bool(b) => Json::Bool(b),
                Value::Int(n) if n >= 0 => Json::Number(n.to_string()),
                v @ (Value::Str(_) | Value::Path(_)) => Json::String(self.to_text(&v)?),
                v => return Err(self.expected("a string, a Boolean or a positive integer", &v)),
            };
            attrs.insert(a.name.name().to_owned(), v);
        }
        Ok(attrs)
    }

    /// `builtins.fetchTree`
    pub fn fetch_tree(&self, v: &Value) -> R {
        let attrs = self.fetch_attrs(v)?;
        let store_path = flake_lock::store_path(&attrs);
        // Those that the fetcher would have to find out.
        let (Some(store_path), true) = (store_path, attrs.contains_key("lastModified")) else {
            return Err(Error::unsupported("to fetch what isn't locked, with 'narHash' and 'lastModified'"));
        };
        let store_path = store_path.to_string();
        if Path::new(&store_path).exists() {
            self.add_origin(&store_path, Path::new(&store_path));
        } else if !self.has_origin(&store_path) {
            let Some(fetch) = &self.options.fetch else {
                let url = flake_ref::to_url(&attrs).unwrap_or_else(|| Json::Object(attrs).dump());
                return Err(Error::unsupported(format!("to fetch {url}")));
            };
            let path = fetch(&attrs).map_err(|e| Error::with_code("eval.fetch", e))?;
            self.add_origin(&store_path, &path);
        }
        Ok(info(&store_path, &attrs))
    }
}

fn stale(what: &str) -> Box<Error> {
    let message = format!("{what}; `nix flake lock` updates it");
    Error::with_code("eval.flake-lock", message)
}

fn lock_error(e: flake_lock::LockError) -> Box<Error> {
    Error::with_code("eval.flake-lock", e.to_string())
}

/// The attributes that a flake sees of a source.
fn info(store_path: &str, locked: &Attrs) -> Value {
    let mut set = vec![("outPath", Value::string(store_path, context(CtxElem::Opaque(store_path.into()))))];
    let text = |key: &str| locked.get(key).and_then(Json::as_str);
    let number = |key: &str| locked.get(key).and_then(Json::as_u64);
    for key in ["narHash", "rev", "dirtyRev", "dirtyShortRev"] {
        set.extend(text(key).map(|s| (key, Value::str(s))));
    }
    if let Some(rev) = text("rev") {
        set.push(("shortRev", Value::str(rev.get(..7).unwrap_or(rev))));
    }
    if text("type") == Some("git") {
        set.push(("submodules", Value::Bool(locked.get("submodules") == Some(&Json::Bool(true)))));
    }
    if let Some(n) = number("revCount") {
        set.push(("revCount", Value::Int(n as i64)));
    }
    if let Some(n) = number("lastModified") {
        let (hours, minutes, seconds) = (n / 3600 % 24, n / 60 % 60, n % 60);
        let date = flake_lock::date(n).replace('-', "");
        set.push(("lastModified", Value::Int(n as i64)));
        set.push(("lastModifiedDate", Value::str(format!("{date}{hours:02}{minutes:02}{seconds:02}"))));
    }
    Value::attrs(set.into_iter().map(|(name, value)| crate::value::Attr::new(name, value)).collect())
}
