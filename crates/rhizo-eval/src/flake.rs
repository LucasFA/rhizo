//! Flakes, from a source and its lock file, and `builtins.fetchTree` with a
//! reference that is locked. What it takes to get a source is up to
//! [`Fetch`]; where it would be in the store follows from its NAR hash.

use crate::lock::{Update, stale};
use crate::store::context;
use crate::value::{CtxElem, Value};
use crate::{Error, Eval, Pos, R};
use rhizo_core::flake_lock::{self, LockFile};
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
        // Whether it is for the inputs that `flake.nix` has now.
        let now = self.lock(source, dir, Some(&lock), &Update::default(), None)?.lock;
        if let Some(what) = stale(&lock, &now) {
            return Err(Error::with_code(
                "eval.flake-lock",
                format!("{what}; `rhizo flake lock` updates it"),
            ));
        }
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

    /// The lock file in a directory of a source, if it has one.
    pub(crate) fn lock_file(&self, dir: &str) -> R<Option<LockFile>> {
        let path = self.real(&format!("{dir}/flake.lock"))?;
        match std::fs::read_to_string(&path) {
            Ok(text) => LockFile::parse(&text).map(Some).map_err(lock_error),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(Error::new(format!("{path}: {e}"))),
        }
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
