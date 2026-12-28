//! Lock files of flakes: which source each input is, also of inputs of
//! inputs. It follows Nix's `lockFlake`, so the files are the same.

use crate::flake::Source;
use crate::value::{Attr, Sym, Value};
use crate::{Error, Eval, Pos, R};
use rhizo_core::flake_lock::{InputRef, LockFile, LockNode};
use rhizo_core::flake_ref::{self, Attrs};
use rhizo_core::json::Json;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

type Path = Vec<String>;

/// What a reference means now.
pub struct Resolved {
    /// The locked reference, without `dir`.
    pub locked: Attrs,
    pub path: PathBuf,
    /// Where the flake is in it, if a registry says so.
    pub dir: Option<String>,
}

/// Finds out what a reference that isn't locked means.
pub type Resolve<'a> = &'a dyn Fn(&Attrs) -> Result<Resolved, String>;

/// Which inputs to lock again, though nothing changed about them.
#[derive(Debug, Clone, Default)]
pub struct Update {
    pub all: bool,
    pub inputs: BTreeSet<Path>,
}

/// How a lock file differs from the one before.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub input: String,
    /// What it was, unless it is new.
    pub before: Option<String>,
    /// What it is, unless it is gone.
    pub after: Option<String>,
}

/// A new lock file.
pub struct Relocked {
    pub lock: LockFile,
    pub changes: Vec<Change>,
    /// Declarations that have no effect.
    pub warnings: Vec<String>,
}

/// What a flake says about an input.
#[derive(Debug, Clone)]
struct Declared {
    reference: Option<Attrs>,
    flake: bool,
    /// From the root of the lock file.
    follows: Option<Path>,
    inputs: BTreeMap<String, Declared>,
}

/// What a flake says about an input of an input.
struct Override {
    input: Declared,
    /// The flake that says so.
    place: Place,
}

/// Where a flake is: its directory, and the path to it as an input.
#[derive(Debug, Clone)]
struct Place {
    dir: String,
    input: Path,
}

#[derive(Debug, Clone)]
enum Edge {
    Node(usize),
    Follows(Path),
}

#[derive(Debug, Default)]
struct Node {
    /// Nothing if it would have to be resolved, but that is not allowed.
    locked: Option<Attrs>,
    original: Option<Attrs>,
    flake: bool,
    parent: Option<Path>,
    inputs: BTreeMap<String, Edge>,
}

struct Locker<'a> {
    eval: &'a Eval,
    resolve: Option<Resolve<'a>>,
    update: &'a Update,
    nodes: Vec<Node>,
    overrides: BTreeMap<Path, Override>,
    /// References that are being locked.
    parents: Vec<Attrs>,
    updated: BTreeSet<Path>,
    warnings: Vec<String>,
}

/// A node of an earlier lock file.
type Old<'a> = Option<(&'a LockFile, &'a LockNode)>;

pub(crate) fn show(attrs: &Attrs) -> String {
    flake_ref::to_url(attrs).unwrap_or_else(|| Json::Object(attrs.clone()).dump())
}

fn error(message: impl Into<String>) -> Box<Error> {
    Error::with_code("eval.flake-lock", message.into())
}

fn text<'a>(attrs: &'a Attrs, key: &str) -> Option<&'a str> {
    attrs.get(key).and_then(Json::as_str)
}

/// What to fetch if `about` a flake there is something that `locked` doesn't
/// have.
pub fn again(locked: &Attrs, about: Attrs) -> Option<Attrs> {
    if about.iter().all(|(key, value)| locked.get(key) == Some(value)) {
        return None;
    }
    let mut attrs = locked.clone();
    attrs.extend(about);
    if text(&attrs, "type") == Some("git") {
        // These are about what was fetched.
        for key in ["narHash", "lastModified", "revCount", "dirtyRev", "dirtyShortRev"] {
            attrs.remove(key);
        }
    }
    Some(attrs)
}

/// The path of a `path:` input in the flake that has it.
fn relative(attrs: &Attrs) -> Option<&str> {
    text(attrs, "path").filter(|path| text(attrs, "type") == Some("path") && !path.starts_with('/'))
}

fn join(path: &[String], name: &str) -> Path {
    path.iter().cloned().chain([name.to_owned()]).collect()
}

/// An input path such as `a/b`.
pub fn input_path(s: &str) -> Path {
    s.split('/').filter(|part| !part.is_empty()).map(str::to_owned).collect()
}

/// `path` as seen from the directory `dir`, without `.` and `..`.
fn below(dir: &str, path: &str) -> String {
    let mut parts: Vec<&str> = dir.split('/').filter(|part| !part.is_empty()).collect();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => drop(parts.pop()),
            part => parts.push(part),
        }
    }
    format!("/{}", parts.join("/"))
}

impl Eval {
    /// The lock file for the flake in the directory `dir` of `source`, given
    /// the one that it has. Without `resolve`, what isn't in there yet has no
    /// `locked`.
    pub fn lock(
        &self,
        source: &Source,
        dir: &str,
        old: Option<&LockFile>,
        update: &Update,
        resolve: Option<Resolve>,
    ) -> R<Relocked> {
        self.add_origin(&source.store_path, &source.path);
        let root = Node { flake: true, ..Node::default() };
        let mut locker = Locker {
            eval: self,
            resolve,
            update,
            nodes: vec![root],
            overrides: BTreeMap::new(),
            parents: Vec::new(),
            updated: BTreeSet::new(),
            warnings: Vec::new(),
        };
        let place = Place { dir: below(&source.store_path, dir), input: Vec::new() };
        let inputs = self.inputs_of(&place)?;
        let before = old.filter(|_| !update.all).map(|old| (old, &old.nodes[&old.root]));
        locker.inputs(&inputs, 0, before, &[], &place, false)?;
        if let Some(input) = update.inputs.difference(&locker.updated).next() {
            return Err(error(format!("there is no input '{}'", input.join("/"))));
        }
        let lock = locker.finish();
        // Follows that lead in a circle.
        for node in lock.nodes.values() {
            for input in node.inputs.values() {
                lock.target(input).map_err(|e| error(e.to_string()))?;
            }
        }
        let changes = changes(old, &lock);
        Ok(Relocked { lock, changes, warnings: locker.warnings })
    }

    /// What the flake in the directory `dir` of `source` says about how to get
    /// it: `inputs.self`.
    pub fn about_self(&self, source: &Source, dir: &str) -> R<Attrs> {
        self.add_origin(&source.store_path, &source.path);
        let flake = self.import(&format!("{}/flake.nix", below(&source.store_path, dir)))?;
        let Some(about) = self.select_path(&flake, &["inputs", "self"])? else { return Ok(Attrs::new()) };
        let about = self.fetch_attrs(&about)?;
        for (key, value) in &about {
            match key.as_str() {
                "lfs" if *value != Json::Bool(false) => return Err(Error::unsupported("inputs.self.lfs")),
                "submodules" | "lfs" => {}
                _ => return Err(error(format!("inputs.self cannot have '{key}'"))),
            }
        }
        Ok(about)
    }

    /// Gets a flake again if it wants to have more in its source, such as
    /// submodules.
    pub(crate) fn complete(&self, found: Resolved, dir: &str, resolve: Resolve) -> R<Resolved> {
        let store_path = rhizo_core::flake_lock::store_path(&found.locked)
            .ok_or_else(|| error("it has no NAR hash"))?
            .to_string();
        let source = Source { store_path, path: found.path.clone(), locked: found.locked.clone() };
        match again(&found.locked, self.about_self(&source, dir)?) {
            None => Ok(found),
            Some(attrs) if text(&attrs, "type") != Some("git") => Ok(Resolved { locked: attrs, ..found }),
            Some(attrs) => {
                let more = resolve(&attrs).map_err(|e| Error::with_code("eval.fetch", e))?;
                Ok(Resolved { dir: found.dir, ..more })
            }
        }
    }

    /// The inputs that a `flake.nix` has.
    fn inputs_of(&self, place: &Place) -> R<BTreeMap<String, Declared>> {
        let flake = self.import(&format!("{}/flake.nix", place.dir))?;
        let flake = self.force_attrs(&flake, Pos::NONE)?;
        let mut inputs = match flake.get(Sym::new("inputs")) {
            Some(v) => self.declared(v, place, true)?,
            None => BTreeMap::new(),
        };
        let Some(outputs) = flake.get(Sym::new("outputs")) else {
            return Err(Error::new(format!("{}/flake.nix has no outputs", place.dir)));
        };
        // Without a declaration, an argument is a name of the registry.
        if let Value::Lambda(f) = self.force(outputs)? {
            for (name, ..) in f.code.formals.iter().flat_map(|formals| &formals.list) {
                if name.name() != "self" {
                    let name = name.name();
                    let reference = Some(flake_ref::parse(name, true).map_err(Error::new)?);
                    let input = Declared { reference, flake: true, follows: None, inputs: BTreeMap::new() };
                    inputs.entry(name.to_owned()).or_insert(input);
                }
            }
        }
        Ok(inputs)
    }

    fn declared(&self, v: &Value, place: &Place, top: bool) -> R<BTreeMap<String, Declared>> {
        let mut inputs = BTreeMap::new();
        for a in self.force_attrs(v, Pos::NONE)?.iter() {
            match a.name.name() {
                // Not an input, see `about_self`.
                "self" if top => {}
                "self" => return Err(error("'self' cannot be an input of an input")),
                name => drop(inputs.insert(name.to_owned(), self.declared_input(&a.value, place)?)),
            }
        }
        Ok(inputs)
    }

    fn declared_input(&self, v: &Value, place: &Place) -> R<Declared> {
        let mut input = Declared { reference: None, flake: true, follows: None, inputs: BTreeMap::new() };
        let (mut attrs, mut url) = (Vec::new(), None);
        for a in self.force_attrs(v, Pos::NONE)?.iter() {
            match a.name.name() {
                "url" => {
                    url = Some(match self.force(&a.value)? {
                        Value::Path(path) => format!("path:{}", self.path_from(&path.to_string(), place)?),
                        v => self.force_plain(&v)?,
                    });
                }
                "flake" => input.flake = self.force_bool(&a.value)?,
                "inputs" => input.inputs = self.declared(&a.value, place, false)?,
                "follows" => {
                    let path = input_path(&self.force_plain(&a.value)?);
                    input.follows = Some(place.input.iter().cloned().chain(path).collect());
                }
                _ => attrs.push(Attr { name: a.name, pos: a.pos, value: a.value.clone() }),
            }
        }
        let mut attrs = self.fetch_attrs(&Value::attrs(attrs))?;
        if attrs.contains_key("type") {
            if let Some(url) = url {
                attrs.insert("url".into(), Json::String(url));
            }
            attrs.retain(|key, value| key != "dir" || value.as_str() != Some(""));
            input.reference = Some(attrs);
        } else if let Some(unknown) = attrs.keys().next() {
            return Err(error(format!("an input has '{unknown}', but no 'type'")));
        } else if let Some(url) = url {
            input.reference = Some(flake_ref::parse(&url, input.flake).map_err(Error::new)?);
        }
        if input.reference.is_some() && input.follows.is_some() {
            return Err(error("an input has both a reference and 'follows'"));
        }
        Ok(input)
    }

    /// A path that `flake.nix` has, from where that is.
    fn path_from(&self, path: &str, place: &Place) -> R<String> {
        let (path, dir) = (below(path, ""), below(&place.dir, ""));
        let (path, dir): (Vec<&str>, Vec<&str>) = (path.split('/').collect(), dir.split('/').collect());
        let same = path.iter().zip(&dir).take_while(|(a, b)| a == b).count();
        // `/nix/store/…-source` have to be the same.
        if same < 4 {
            return Err(error(format!("the input {} is not in the source of its flake", path.join("/"))));
        }
        let up = std::iter::repeat_n("..", dir.len() - same);
        let path = up.chain(path[same..].iter().copied()).collect::<Vec<_>>().join("/");
        Ok(if path.is_empty() { ".".to_owned() } else { path })
    }
}

impl Locker<'_> {
    /// Locks the inputs of a node, given the node that it was before.
    /// `follows` is what paths in `old` start from. If `trusted`, the
    /// declarations are from `old` too.
    fn inputs(
        &mut self,
        inputs: &BTreeMap<String, Declared>,
        node: usize,
        old: Old,
        follows: &[String],
        place: &Place,
        trusted: bool,
    ) -> R<()> {
        for (name, input) in inputs {
            self.add_overrides(input, &join(&place.input, name), place);
        }
        for path in self.overrides.keys() {
            if let Some((name, parent)) = path.split_last()
                && parent == place.input
                && !inputs.contains_key(name)
            {
                let warning = format!("'{}' is no input, but is declared as one", path.join("/"));
                self.warnings.push(warning);
            }
        }
        for (name, input) in inputs {
            let edge = self.input(name, input, old, follows, place, trusted).map_err(|mut e| {
                let path = join(&place.input, name).join("/");
                if !e.message.starts_with("input '") {
                    e.message = format!("input '{path}': {}", e.message);
                }
                e
            })?;
            self.nodes[node].inputs.insert(name.clone(), edge);
        }
        Ok(())
    }

    /// Flakes closer to the root come first, and win.
    fn add_overrides(&mut self, input: &Declared, path: &[String], place: &Place) {
        for (name, input) in &input.inputs {
            let path = join(path, name);
            if input.reference.is_some() || input.follows.is_some() {
                let new = || Override { input: input.clone(), place: place.clone() };
                self.overrides.entry(path.clone()).or_insert_with(new);
            }
            self.add_overrides(input, &path, place);
        }
    }

    fn input(
        &mut self,
        name: &str,
        declared: &Declared,
        old: Old,
        follows: &[String],
        place: &Place,
        trusted: bool,
    ) -> R<Edge> {
        let path = join(&place.input, name);
        self.updated.insert(path.clone());
        let (input, from) = match self.overrides.get(&path) {
            Some(o) => (Declared { flake: declared.flake, ..o.input.clone() }, o.place.clone()),
            None => (declared.clone(), place.clone()),
        };
        if let Some(target) = input.follows {
            return Ok(Edge::Follows(target));
        }
        let reference = input.reference.unwrap_or_else(|| {
            [("type", "indirect"), ("id", name)].map(|(k, v)| (k.into(), Json::String(v.into()))).into()
        });
        let parent = relative(&reference).map(|_| from.input.clone());
        // Where a relative input is.
        let at = relative(&reference).map(|path| {
            let dir = text(&reference, "dir").unwrap_or_default();
            Place { dir: below(&below(&from.dir, path), dir), input: join(&place.input, name) }
        });

        let before = old.filter(|_| !self.update.inputs.contains(&path)).and_then(|(lock, node)| {
            let InputRef::Node(key) = node.inputs.get(name)? else { return None };
            Some((lock, &lock.nodes[key]))
        });
        if let Some((lock, node)) = before
            && let (Some(locked), Some(original)) = (&node.locked, &node.original)
            && flake_ref::canonical(original) == flake_ref::canonical(&reference)
            && node.parent == parent
        {
            let new = self.add(Node {
                locked: Some(locked.clone()),
                original: Some(original.clone()),
                flake: node.flake,
                parent,
                inputs: BTreeMap::new(),
            });
            let is_updated = |u: &Path| u.len() > path.len() && u.starts_with(&path);
            let known = if self.update.inputs.iter().any(is_updated) {
                None
            } else {
                self.known(lock, node, &path, follows, trusted)
            };
            if let Some(inputs) = known {
                let place = Place { dir: place.dir.clone(), input: path };
                self.inputs(&inputs, new, before, follows, &place, true)?;
            } else {
                let place = match at {
                    Some(place) => place,
                    None => {
                        let source = self.eval.fetch_locked(&source_of(locked))?;
                        self.flake_in(&source, text(locked, "dir").unwrap_or_default(), path)?
                    }
                };
                let inputs = self.eval.inputs_of(&place)?;
                self.inputs(&inputs, new, before, follows, &place, false)?;
            }
            return Ok(Edge::Node(new));
        }

        let mut node =
            Node { original: Some(reference.clone()), flake: input.flake, parent, ..Node::default() };
        let Some(resolve) = self.resolve else {
            return Ok(Edge::Node(self.add(node)));
        };
        let place = if let Some(place) = at {
            node.locked = Some(reference.clone());
            place
        } else {
            let mut found = resolve(&reference).map_err(|e| Error::with_code("eval.fetch", e))?;
            if input.flake {
                let dir = found.dir.clone();
                let dir = dir.as_deref().or(text(&reference, "dir")).unwrap_or_default();
                found = self.eval.complete(found, dir, resolve)?;
            }
            let store_path = rhizo_core::flake_lock::store_path(&found.locked)
                .ok_or_else(|| error("it has no NAR hash"))?
                .to_string();
            self.eval.add_origin(&store_path, &found.path);
            let dir = found.dir.filter(|_| input.flake);
            let dir = dir.as_deref().or(text(&reference, "dir")).unwrap_or_default();
            let mut locked = found.locked;
            if !dir.is_empty() {
                locked.insert("dir".into(), Json::String(dir.to_owned()));
            }
            node.locked = Some(locked);
            Place { dir: below(&store_path, dir), input: path.clone() }
        };
        let is_flake = node.flake;
        let new = self.add(node);
        if is_flake {
            if self.parents.contains(&reference) {
                return Err(error(format!("{} is an input of itself", show(&reference))));
            }
            self.parents.push(reference);
            // It may have locked its own inputs.
            let inputs = self.eval.inputs_of(&place)?;
            let lock = self.eval.lock_file(&place.dir)?;
            let before = lock.as_ref().map(|lock| (lock, &lock.nodes[&lock.root]));
            self.inputs(&inputs, new, before, &path, &place, false)?;
            self.parents.pop();
        }
        Ok(Edge::Node(new))
    }

    fn add(&mut self, node: Node) -> usize {
        self.nodes.push(node);
        self.nodes.len() - 1
    }

    fn flake_in(&self, source: &Value, dir: &str, input: Path) -> R<Place> {
        let source = self.eval.force_attrs(source, Pos::NONE)?;
        let path = source.get(Sym::new("outPath")).expect("a source has it");
        Ok(Place { dir: below(&self.eval.to_text(path)?, dir), input })
    }

    /// The inputs of a flake according to a lock file, which saves getting
    /// it. Nothing if it may have others: a `follows` in there that nobody
    /// declares any more has replaced one that is unknown.
    fn known(
        &self,
        lock: &LockFile,
        node: &LockNode,
        path: &[String],
        follows: &[String],
        trusted: bool,
    ) -> Option<BTreeMap<String, Declared>> {
        let mut inputs = BTreeMap::new();
        for (name, input) in &node.inputs {
            let mut declared =
                Declared { reference: None, flake: true, follows: None, inputs: BTreeMap::new() };
            match input {
                InputRef::Node(key) => {
                    declared.reference = lock.nodes[key].original.clone();
                    declared.flake = lock.nodes[key].flake;
                }
                InputRef::Follows(_) if !trusted && !self.overrides.contains_key(&join(path, name)) => {
                    return None;
                }
                InputRef::Follows(to) => {
                    declared.follows = Some(follows.iter().chain(to).cloned().collect());
                }
            }
            inputs.insert(name.clone(), declared);
        }
        Some(inputs)
    }

    /// Names the nodes as Nix does.
    fn finish(&mut self) -> LockFile {
        fn add(nodes: &[Node], i: usize, name: &str, out: &mut BTreeMap<String, LockNode>) -> String {
            let names = (2..).map(|n| format!("{name}_{n}"));
            let mut names = std::iter::once(name.to_owned()).chain(names);
            let key = names.find(|name| !out.contains_key(name)).expect("one is free");
            let node = &nodes[i];
            out.insert(
                key.clone(),
                LockNode {
                    inputs: BTreeMap::new(),
                    locked: node.locked.clone(),
                    original: node.original.clone(),
                    parent: node.parent.clone(),
                    flake: node.flake,
                },
            );
            for (name, edge) in &node.inputs {
                let edge = match edge {
                    Edge::Node(i) => InputRef::Node(add(nodes, *i, name, out)),
                    Edge::Follows(path) => InputRef::Follows(path.clone()),
                };
                out.get_mut(&key).expect("just added").inputs.insert(name.clone(), edge);
            }
            key
        }
        let mut nodes = BTreeMap::new();
        let root = add(&self.nodes, 0, "root", &mut nodes);
        LockFile { version: 7, root, nodes }
    }
}

/// What `fetch_tree` takes.
fn source_of(locked: &Attrs) -> Value {
    let attrs = locked.iter().filter(|(key, _)| *key != "dir");
    let object = attrs.map(|(k, v)| (k.clone(), v.clone())).collect();
    crate::convert::from_json(&Json::Object(object)).expect("plain values")
}

/// What to say about every input of a lock file.
fn describe(lock: &LockFile) -> BTreeMap<String, (String, Option<&LockNode>)> {
    let mut all = BTreeMap::new();
    for input in lock.inputs().into_iter().flatten() {
        let node = input.node.as_ref().filter(|_| input.follows.is_none()).map(|key| &lock.nodes[key]);
        let what = match (&input.follows, node.and_then(|node| node.locked.as_ref())) {
            (Some(path), _) => format!("follows '{}'", path.join("/")),
            (None, Some(locked)) => show(locked),
            (None, None) => String::new(),
        };
        all.insert(input.path.join("/"), (what, node));
    }
    all
}

fn changes(old: Option<&LockFile>, new: &LockFile) -> Vec<Change> {
    let (before, after) = (old.map(describe).unwrap_or_default(), describe(new));
    let names: BTreeSet<&String> = before.keys().chain(after.keys()).collect();
    let mut changes = Vec::new();
    for name in names {
        let (was, is) = (before.get(name), after.get(name));
        let same =
            |node: &LockNode| (node.locked.clone(), node.original.clone(), node.flake, node.parent.clone());
        let key =
            |v: Option<&(String, Option<&LockNode>)>| v.map(|(what, node)| (what.clone(), node.map(same)));
        if key(was) != key(is) {
            let what = |v: Option<&(String, _)>| v.map(|(what, _)| what.clone());
            changes.push(Change { input: name.clone(), before: what(was), after: what(is) });
        }
    }
    changes
}

/// Why a lock file is not for its flake any more, from what [`Eval::lock`]
/// makes of it without resolving anything.
pub(crate) fn stale(old: &LockFile, new: &LockFile) -> Option<String> {
    let (before, after) = (describe(old), describe(new));
    let name = changes(Some(old), new).into_iter().next()?.input;
    let original = |node: &LockNode| node.original.as_ref().map(show).unwrap_or_default();
    Some(match (before.get(&name), after.get(&name)) {
        (_, None) => format!("input '{name}' is not in flake.nix"),
        (None, _) => format!("input '{name}' is not in flake.lock"),
        (Some((was, old)), Some((is, new))) => {
            let is = new.map_or(is.clone(), |new| format!("is {}", original(new)));
            let was = match old {
                Some(old) => format!("is {}", original(old)),
                None => was.clone(),
            };
            if is == was {
                format!("input '{name}' is declared in another way")
            } else {
                format!("input '{name}' {is}, but in flake.lock it {was}")
            }
        }
    })
}
