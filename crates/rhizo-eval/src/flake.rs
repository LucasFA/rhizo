//! Flakes, from a source and its lock file.

use crate::fetch::{info, to_value};
use crate::lock::{Update, stale};
use crate::value::Value;
use crate::{Error, Eval, Pos, R};
use rhizo_core::flake_lock::{self, LockFile};
use rhizo_core::flake_ref::Attrs;
use rhizo_core::json::Json;
use std::collections::BTreeMap;
use std::path::PathBuf;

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
            ("rootInfo", to_value(info(&source.store_path, &source.locked))),
            ("rootDir", Value::str(dir)),
            ("fetch", Value::Builtin(&crate::builtins::FETCH_LOCKED)),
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
}

fn lock_error(e: flake_lock::LockError) -> Box<Error> {
    Error::with_code("eval.flake-lock", e.to_string())
}
