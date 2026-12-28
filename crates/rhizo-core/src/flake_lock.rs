//! `flake.lock` files (versions 5 to 7): the locked input graph, `follows`
//! resolution, and where each locked input lands in the store.
//!
//! A lock file is a graph of nodes keyed by name. Each input of a node
//! either names another node or *follows* an input path, which is always
//! resolved from the root (as Nix's `LockFile::findInput` does).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use crate::json::{self, Json};
use crate::store_path::{self, IngestionMethod};
use crate::{StorePath, base64};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockError(pub String);

impl fmt::Display for LockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "flake.lock: {}", self.0)
    }
}

impl std::error::Error for LockError {}

impl LockError {
    pub fn code(&self) -> &'static str {
        "flake.lock"
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputRef {
    Node(String),
    Follows(Vec<String>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct LockNode {
    pub inputs: BTreeMap<String, InputRef>,
    /// The locked flake reference as attributes; absent for the root.
    pub locked: Option<BTreeMap<String, Json>>,
    pub original: Option<BTreeMap<String, Json>>,
    /// The input path of the flake that a relative `path:` is relative to.
    pub parent: Option<Vec<String>>,
    /// `false` for inputs declared with `flake = false`.
    pub flake: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LockFile {
    pub version: u64,
    pub root: String,
    pub nodes: BTreeMap<String, LockNode>,
}

/// One input path of the lock, such as `home-manager/nixpkgs`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Input {
    pub path: Vec<String>,
    /// The input path it follows, if it is declared with `follows`.
    pub follows: Option<Vec<String>>,
    /// The node it resolves to; `None` if a `follows` leads nowhere.
    pub node: Option<String>,
}

fn err<T>(msg: impl Into<String>) -> Result<T, LockError> {
    Err(LockError(msg.into()))
}

fn input_path(path: &[Json]) -> Option<Vec<String>> {
    path.iter().map(|p| p.as_str().map(str::to_owned)).collect()
}

impl LockFile {
    pub fn parse(text: &str) -> Result<LockFile, LockError> {
        let j = json::parse(text).map_err(LockError)?;
        let version =
            j.get("version").and_then(Json::as_u64).ok_or_else(|| LockError("no version".into()))?;
        if !(5..=7).contains(&version) {
            return err(format!("unsupported version {version} (rhizo reads versions 5 to 7)"));
        }
        let root =
            j.get("root").and_then(Json::as_str).ok_or_else(|| LockError("no root".into()))?.to_owned();
        let mut nodes = BTreeMap::new();
        for (name, n) in
            j.get("nodes").and_then(Json::as_object).ok_or_else(|| LockError("no nodes".into()))?
        {
            let mut inputs = BTreeMap::new();
            for (k, v) in n.get("inputs").and_then(Json::as_object).into_iter().flatten() {
                let r = match v {
                    Json::String(s) => InputRef::Node(s.clone()),
                    Json::Array(path) => InputRef::Follows(
                        input_path(path)
                            .ok_or_else(|| LockError(format!("node {name}: input {k}: bad follows path")))?,
                    ),
                    _ => return err(format!("node {name}: input {k}: expected a node name or a path")),
                };
                inputs.insert(k.clone(), r);
            }
            let attrs = |key: &str| -> Result<Option<BTreeMap<String, Json>>, LockError> {
                match n.get(key) {
                    None => Ok(None),
                    Some(Json::Object(m)) => Ok(Some(m.clone())),
                    Some(_) => err(format!("node {name}: {key} is not an object")),
                }
            };
            let parent = n.get("parent").and_then(Json::as_array).and_then(input_path);
            let flake = !matches!(n.get("flake"), Some(Json::Bool(false)));
            nodes.insert(
                name.clone(),
                LockNode { inputs, locked: attrs("locked")?, original: attrs("original")?, parent, flake },
            );
        }
        let lock = LockFile { version, root, nodes };
        if !lock.nodes.contains_key(&lock.root) {
            return err(format!("root node {} does not exist", lock.root));
        }
        for (name, n) in &lock.nodes {
            for r in n.inputs.values() {
                if let InputRef::Node(to) = r
                    && !lock.nodes.contains_key(to)
                {
                    return err(format!("node {name} refers to node {to}, which does not exist"));
                }
            }
        }
        Ok(lock)
    }

    /// The text of the file, as Nix writes it.
    pub fn show(&self) -> String {
        let text = |s: &String| Json::String(s.clone());
        let list = |path: &Vec<String>| Json::Array(path.iter().map(text).collect());
        let node = |node: &LockNode| {
            let mut out = BTreeMap::new();
            if !node.inputs.is_empty() {
                let edge = |input: &InputRef| match input {
                    InputRef::Node(name) => text(name),
                    InputRef::Follows(path) => list(path),
                };
                let inputs = node.inputs.iter().map(|(name, input)| (name.clone(), edge(input)));
                out.insert("inputs".to_owned(), Json::Object(inputs.collect()));
            }
            for (key, attrs) in [("locked", &node.locked), ("original", &node.original)] {
                if let Some(attrs) = attrs {
                    out.insert(key.to_owned(), Json::Object(attrs.clone()));
                }
            }
            if !node.flake {
                out.insert("flake".to_owned(), Json::Bool(false));
            }
            if let Some(path) = &node.parent {
                out.insert("parent".to_owned(), list(path));
            }
            Json::Object(out)
        };
        let nodes = self.nodes.iter().map(|(name, n)| (name.clone(), node(n))).collect();
        let file = BTreeMap::from([
            ("nodes".to_owned(), Json::Object(nodes)),
            ("root".to_owned(), text(&self.root)),
            ("version".to_owned(), Json::Number(self.version.to_string())),
        ]);
        Json::Object(file).pretty() + "\n"
    }

    /// The node an input path resolves to, following `follows`; `None` if
    /// the path leads nowhere.
    pub fn resolve(&self, path: &[String]) -> Result<Option<&str>, LockError> {
        self.resolve_depth(path, 0)
    }

    /// The node that an input of a node is; `None` if a `follows` leads
    /// nowhere.
    pub fn target<'a>(&'a self, input: &'a InputRef) -> Result<Option<&'a str>, LockError> {
        match input {
            InputRef::Node(name) => Ok(Some(name)),
            InputRef::Follows(path) => self.resolve(path),
        }
    }

    fn resolve_depth(&self, path: &[String], depth: usize) -> Result<Option<&str>, LockError> {
        if depth > 64 {
            return err(format!("follows cycle through {}", path.join("/")));
        }
        let mut pos: &str = &self.root;
        for elem in path {
            match self.nodes[pos].inputs.get(elem) {
                Some(InputRef::Node(n)) => pos = n,
                Some(InputRef::Follows(f)) => match self.resolve_depth(f, depth + 1)? {
                    Some(n) => pos = n,
                    None => return Ok(None),
                },
                None => return Ok(None),
            }
        }
        Ok(Some(pos))
    }

    /// Every input path, depth first in sorted order. The inputs of a node
    /// are listed under the path that reaches it directly, not under paths
    /// that only follow to it.
    pub fn inputs(&self) -> Result<Vec<Input>, LockError> {
        let mut out = Vec::new();
        let mut ancestors = BTreeSet::new();
        self.walk(&self.root, &mut Vec::new(), &mut ancestors, &mut out)?;
        Ok(out)
    }

    fn walk<'a>(
        &'a self,
        node: &'a str,
        path: &mut Vec<String>,
        ancestors: &mut BTreeSet<&'a str>,
        out: &mut Vec<Input>,
    ) -> Result<(), LockError> {
        if !ancestors.insert(node) {
            return Ok(()); // A cycle of direct references; already listed above.
        }
        for (name, r) in &self.nodes[node].inputs {
            path.push(name.clone());
            match r {
                InputRef::Node(n) => {
                    out.push(Input { path: path.clone(), follows: None, node: Some(n.clone()) });
                    self.walk(n, path, ancestors, out)?;
                }
                InputRef::Follows(f) => out.push(Input {
                    path: path.clone(),
                    follows: Some(f.clone()),
                    node: self.resolve(f)?.map(str::to_owned),
                }),
            }
            path.pop();
        }
        ancestors.remove(node);
        Ok(())
    }
}

/// Where a locked input is in the store: its NAR hash added as a source
/// named `source`, as Nix's fetchers do.
pub fn store_path(locked: &BTreeMap<String, Json>) -> Option<StorePath> {
    store_path_named("source", locked)
}

/// The same for a source that has another name.
pub fn store_path_named(name: &str, locked: &BTreeMap<String, Json>) -> Option<StorePath> {
    let nar_hash = locked.get("narHash")?.as_str()?;
    let digest: [u8; 32] = base64::decode_lenient(nar_hash.strip_prefix("sha256-")?)?.try_into().ok()?;
    store_path::make_fixed_output(name, IngestionMethod::Recursive, "sha256", &digest).ok()
}

/// `YYYY-MM-DD` for a Unix time, in UTC.
pub fn date(unix: u64) -> String {
    // Howard Hinnant's civil_from_days.
    let z = (unix / 86_400) as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOCK: &str = r#"{
      "nodes": {
        "a": { "inputs": { "nixpkgs": [ "nixpkgs" ], "util": "util" },
               "locked": { "type": "github", "owner": "o", "repo": "a", "rev": "r1",
                           "narHash": "sha256-9v7b6pvlx1WyNgmmyRbquy/NZUev21epOQBK3x6jFUM=" } },
        "b": { "inputs": { "nixpkgs": "nixpkgs_2", "util": [ "a", "util" ] }, "flake": false,
               "locked": { "type": "path", "path": "/x", "lastModified": 1 } },
        "nixpkgs": { "locked": { "type": "github", "owner": "NixOS", "repo": "nixpkgs", "rev": "n1" } },
        "nixpkgs_2": { "locked": { "type": "github", "owner": "NixOS", "repo": "nixpkgs", "rev": "n2" } },
        "util": { "locked": { "type": "indirect", "id": "util" } },
        "root": { "inputs": { "a": "a", "b": "b", "nixpkgs": "nixpkgs", "gone": [ "nope", "x" ] } }
      },
      "root": "root",
      "version": 7
    }"#;

    fn p(s: &str) -> Vec<String> {
        s.split('/').map(str::to_owned).collect()
    }

    #[test]
    fn resolves_follows_from_the_root() {
        let l = LockFile::parse(LOCK).unwrap();
        assert_eq!(l.resolve(&p("a/nixpkgs")).unwrap(), Some("nixpkgs"));
        assert_eq!(l.resolve(&p("b/util")).unwrap(), Some("util"));
        assert_eq!(l.resolve(&p("b/nixpkgs")).unwrap(), Some("nixpkgs_2"));
        assert_eq!(l.resolve(&p("gone")).unwrap(), None);
        assert!(!l.nodes["b"].flake);
        let listed: Vec<(String, Option<String>)> =
            l.inputs().unwrap().into_iter().map(|i| (i.path.join("/"), i.node)).collect();
        let want = [
            ("a", Some("a")),
            ("a/nixpkgs", Some("nixpkgs")),
            ("a/util", Some("util")),
            ("b", Some("b")),
            ("b/nixpkgs", Some("nixpkgs_2")),
            ("b/util", Some("util")),
            ("gone", None),
            ("nixpkgs", Some("nixpkgs")),
        ];
        assert_eq!(listed, want.map(|(a, b)| (a.to_owned(), b.map(str::to_owned))));
    }

    #[test]
    fn rejects_bad_locks() {
        let cyclic = r#"{"nodes":{"root":{"inputs":{"a":["b"],"b":["a"]}}},"root":"root","version":7}"#;
        assert!(LockFile::parse(cyclic).unwrap().resolve(&p("a")).is_err());
        for bad in [
            r#"{"nodes":{"root":{}},"root":"root","version":4}"#,
            r#"{"nodes":{"root":{"inputs":{"a":"missing"}}},"root":"root","version":7}"#,
            r#"{"nodes":{},"root":"root","version":7}"#,
        ] {
            assert!(LockFile::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn dates() {
        assert_eq!(date(0), "1970-01-01");
        assert_eq!(date(1797333387), "2026-12-15");
        assert_eq!(date(951_782_400), "2000-02-29");
    }
}
