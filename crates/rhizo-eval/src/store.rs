//! Files, paths in the store and derivations.

use crate::eval::Coerce;
use crate::value::{Attr, Ctx, CtxElem, Sym, Value};
use crate::{Error, Eval, Pos, R};
use rhizo_core::derivation::Output;
use rhizo_core::evaluated::{Content, Evaluated};
use rhizo_core::hash::{self, Hasher};
use rhizo_core::json::Json;
use rhizo_core::narinfo::NarInfo;
use rhizo_core::store_path::{self, IngestionMethod, StorePath};
use rhizo_core::{Derivation, DrvError, DrvHasher, base64, drv_json, nar, nixbase32, store};
use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

pub const STORE_DIR: &str = "/nix/store";

/// The files that `<nix/…>` finds.
const OWN_FILES: &str = "/__corepkgs__";

/// A path in a store, which perhaps isn't at the place that its name says.
pub struct Realised {
    pub real: PathBuf,
    pub info: NarInfo,
}

/// Builds an output of a derivation that was evaluated, unless there is one
/// already, and gives it with everything it refers to.
pub type Build = Arc<dyn Fn(&Evaluated, &str, &str) -> Result<Vec<Realised>, Box<Error>> + Send + Sync>;

type Load = fn(&str) -> Result<Derivation, DrvError>;

/// What Nix would have written to the store.
pub struct Store {
    /// By the path of its `.drv` file.
    drvs: RefCell<HashMap<Rc<str>, Derivation>>,
    hasher: RefCell<DrvHasher<Load>>,
    /// Files of `builtins.toFile`.
    texts: RefCell<HashMap<Rc<str>, Rc<crate::Str>>>,
    /// The store paths of files that were added, and the other way round.
    added: RefCell<HashMap<String, Rc<str>>>,
    origins: RefCell<HashMap<Rc<str>, String>>,
    /// Files that Nix would have copied to the store.
    files: RefCell<HashMap<String, Content>>,
    /// What was built, or is needed by that.
    built: RefCell<HashMap<Rc<str>, NarInfo>>,
}

impl Default for Store {
    fn default() -> Self {
        Store {
            drvs: RefCell::default(),
            hasher: RefCell::new(DrvHasher::new(store::read_drv)),
            texts: RefCell::default(),
            added: RefCell::default(),
            origins: RefCell::default(),
            files: RefCell::default(),
            built: RefCell::default(),
        }
    }
}

pub fn context(elem: CtxElem) -> Ctx {
    Some(Rc::new(BTreeSet::from([elem])))
}

fn at_path(path: &str) -> impl Fn(std::io::Error) -> Box<Error> + '_ {
    move |e| match e.kind() {
        std::io::ErrorKind::NotFound => Error::new(format!("path '{path}' does not exist")),
        _ => Error::new(format!("cannot read {path}: {e}")),
    }
}

const MAX_LINKS: usize = 1024;

/// What a link at `path` leads to.
fn link_target(path: &str, to: &Path) -> String {
    let dir = path.rsplit_once('/').map_or("", |(dir, _)| dir);
    crate::absolute(&to.to_string_lossy(), if dir.is_empty() { "/" } else { dir })
}

/// The store path that `path` is, or is in.
fn store_object(path: &str) -> Option<&str> {
    let rest = path.strip_prefix(STORE_DIR)?.strip_prefix('/')?;
    let base = rest.split('/').next().expect("the first part");
    StorePath::from_base_name(base).ok()?;
    Some(&path[..STORE_DIR.len() + 1 + base.len()])
}

pub fn file_type(t: fs::FileType) -> &'static str {
    match t {
        t if t.is_file() => "regular",
        t if t.is_dir() => "directory",
        t if t.is_symlink() => "symlink",
        _ => "unknown",
    }
}

impl Eval {
    /// Where the file really is: one that Nix would have copied to the store
    /// is still where it came from. Pure evaluation sees only what was added
    /// to the store, or came there as an input.
    pub fn real(&self, path: &str) -> R<String> {
        let path = &*self.follow(path)?;
        let object = store_object(path);
        if let Some(object) = object
            && let Some(origin) = self.store.origins.borrow().get(object)
        {
            return Ok(format!("{origin}{}", &path[object.len()..]));
        }
        if self.options.pure && !object.is_some_and(|o| self.is_text(o)) {
            let message = format!("access to absolute path '{path}' is forbidden in pure evaluation mode");
            return Err(Error::with_code("eval.impure", message));
        }
        Ok(path.to_owned())
    }

    /// [`Eval::real`], and if that is a link, what it leads to.
    pub fn target(&self, path: &str) -> R<String> {
        self.real(&self.resolve(path)?)
    }

    /// What a path leads to, if it is a link in something that was built.
    fn resolve(&self, path: &str) -> R<String> {
        let mut path = path.to_owned();
        for _ in 0..MAX_LINKS {
            path = self.follow(&path)?.into_owned();
            match fs::read_link(self.real(&path)?) {
                Ok(to) if self.is_built(&path) => path = link_target(&path, &to),
                _ => return Ok(path),
            }
        }
        Err(Error::new(format!("too many symbolic links at '{path}'")))
    }

    fn is_built(&self, path: &str) -> bool {
        store_object(path).is_some_and(|object| self.store.built.borrow().contains_key(object))
    }

    /// The path without links in the directories above it. Only of what was
    /// built: links there lead to other store paths, which the system would
    /// look for in the wrong place.
    fn follow<'p>(&self, path: &'p str) -> R<Cow<'p, str>> {
        let mut path = Cow::Borrowed(path);
        for _ in 0..MAX_LINKS {
            let Some(object) = store_object(&path).filter(|_| self.is_built(&path)) else { return Ok(path) };
            let origin = self.store.origins.borrow()[object].clone();
            let mut above = path.match_indices('/').map(|(i, _)| i).filter(|i| *i >= object.len());
            let link = above.find_map(|i| {
                let to = fs::read_link(format!("{origin}{}", &path[object.len()..i])).ok()?;
                Some(link_target(&path[..i], &to) + &path[i..])
            });
            match link {
                Some(to) => path = Cow::Owned(to),
                None => return Ok(path),
            }
        }
        Err(Error::new(format!("too many symbolic links at '{path}'")))
    }

    /// Says where a store path really is.
    pub fn add_origin(&self, object: &str, real: &Path) {
        let real = real.to_string_lossy().into_owned();
        self.store.origins.borrow_mut().insert(object.into(), real);
    }

    /// Says what a store path has to have in it.
    pub fn add_file(&self, object: &str, content: Content) {
        self.store.files.borrow_mut().insert(object.into(), content);
    }

    pub fn has_origin(&self, object: &str) -> bool {
        self.store.origins.borrow().contains_key(object)
    }

    /// Whether `builtins.toFile` made it.
    pub fn is_text(&self, path: &str) -> bool {
        self.store.texts.borrow().contains_key(path)
    }

    pub fn read(&self, path: &str) -> R<Vec<u8>> {
        if let Some(text) = self.store.texts.borrow().get(path) {
            return Ok(text.s.to_vec());
        }
        if path.strip_prefix(OWN_FILES) == Some("/fetchurl.nix") {
            return Ok(include_bytes!("fetchurl.nix").to_vec());
        }
        fs::read(self.target(path)?).map_err(at_path(path))
    }

    /// The file that `import` reads. A link is followed, since paths in the
    /// file are relative to where it really is.
    pub fn source_file(&self, path: &str) -> R<String> {
        let mut path = path.to_owned();
        if self.is_text(&path) || path.starts_with(OWN_FILES) {
            return Ok(path);
        }
        for _ in 0..MAX_LINKS {
            let real = self.real(&path)?;
            match fs::read_link(&real) {
                Ok(to) => path = link_target(&path, &to),
                Err(_) if fs::metadata(&real).map_err(at_path(&path))?.is_dir() => {
                    return Ok(format!("{}/default.nix", path.trim_end_matches('/')));
                }
                Err(_) => return Ok(path),
            }
        }
        Err(Error::new(format!("too many symbolic links at '{path}'")))
    }

    /// What a file refers to in the store, for a string with its contents.
    pub fn references(&self, path: &str, text: &[u8]) -> R<Ctx> {
        let path = &*self.resolve(path)?;
        let refers = |object: &str| {
            let hash = &object.as_bytes()[STORE_DIR.len() + 1..][..32];
            text.windows(hash.len()).any(|w| w == hash)
        };
        let mut found = BTreeSet::new();
        if let Some(known) = self.store.texts.borrow().get(path) {
            found.extend(known.ctx.iter().flat_map(|c| c.iter()).cloned());
        } else if let Some(info) = store_object(path).and_then(|o| self.store.built.borrow().get(o).cloned())
        {
            found.extend(info.references.iter().map(|r| CtxElem::Opaque(r.to_string().into())));
        }
        found.retain(|elem| matches!(elem, CtxElem::Opaque(object) if refers(object)));
        Ok((!found.is_empty()).then(|| Rc::new(found)))
    }

    /// Has an output of a derivation built, unless nobody can.
    fn realise(&self, drv: &str, output: &str) -> R<()> {
        let Some(build) = &self.options.build else { return Ok(()) };
        for Realised { real, info } in build(&self.evaluated_for(drv), drv, output)? {
            let object: Rc<str> = info.store_path.to_string().into();
            self.add_origin(&object, &real);
            self.store.built.borrow_mut().insert(object, info);
        }
        Ok(())
    }

    /// A path to read from. What it needs in the store must be there, or is
    /// built now.
    pub fn readable(&self, v: &Value) -> R<String> {
        let mut ctx = None;
        let path = self.to_path(v, &mut ctx)?;
        for elem in ctx.iter().flat_map(|c| c.iter()) {
            let (CtxElem::Opaque(object) | CtxElem::Deep(object) | CtxElem::Built(object, _)) = elem;
            let is_built = matches!(elem, CtxElem::Built(..));
            let mut object = object.clone();
            if let CtxElem::Built(drv, output) = elem {
                object =
                    self.output_path(drv, output).or(store_object(&path).map(Rc::from)).unwrap_or(object);
                if !self.has_origin(&object) {
                    self.realise(drv, output)?;
                }
            }
            let object = &*object;
            if !self.has_origin(object) && Path::new(object).exists() {
                self.add_origin(object, Path::new(object));
            }
            let known = self.is_text(object) || self.has_origin(object);
            if !known && is_built {
                let message = format!("'{path}' has to be built first (import from derivation)");
                return Err(Error::with_code("eval.ifd", message));
            }
            if !known {
                return Err(Error::new(format!("path '{object}' is not valid")));
            }
        }
        Ok(path)
    }

    /// An absolute path, from a path or a string.
    pub fn to_path(&self, v: &Value, ctx: &mut Ctx) -> R<String> {
        let v = self.force(v)?;
        if let Value::Path(p) = &v {
            return Ok(p.to_string());
        }
        if let Value::Attrs(set) = &v
            && let Some(f) = set.get(self.names.to_string)
        {
            return self.to_path(&self.call(self.force(f)?, std::slice::from_ref(&v), Pos::NONE)?, ctx);
        }
        let mut out = Vec::new();
        self.coerce(&v, Coerce { more: false, copy: false }, &mut out, ctx)?;
        let path = String::from_utf8_lossy(&out);
        if !path.starts_with('/') {
            return Err(Error::new(format!("string '{path}' doesn't represent an absolute path")));
        }
        Ok(crate::canonical(&path))
    }

    /// The store path that a file gets when a string refers to it.
    pub fn copy_to_store(&self, path: &str) -> R<Rc<str>> {
        if let Some(copied) = self.store.added.borrow().get(path) {
            return Ok(copied.clone());
        }
        let name = path.rsplit('/').next().expect("the last part");
        if name.ends_with(".drv") {
            return Err(Error::new("file names are not allowed to end in '.drv'"));
        }
        let object = self.add_path(path, name, true, None)?;
        self.store.added.borrow_mut().insert(path.to_owned(), object.clone());
        Ok(object)
    }

    /// The store path for a copy of `path`: of its NAR, or else its contents.
    fn add_path(&self, path: &str, name: &str, recursive: bool, filter: Option<&Value>) -> R<Rc<str>> {
        let mut hasher = Hasher::new("sha256").expect("a known algorithm");
        let mut real = self.real(path)?;
        // Only of the directories around it, unless Nix was asked for more.
        if let Some((dir, base)) = real.rsplit_once('/')
            && !dir.is_empty()
        {
            let dir = fs::canonicalize(dir).map_err(at_path(path))?;
            real = format!("{}/{base}", dir.display());
        }
        let text = self.store.texts.borrow().get(path).map(|text| text.s.to_vec());
        let content = if text.is_some() || !recursive {
            let text = text.map_or_else(|| fs::read(&real).map_err(at_path(path)), Ok)?;
            let file = if recursive { &nar::of_file(&text) } else { &text };
            hasher.write_all(file).expect("hashing cannot fail");
            Content::File { text, recursive }
        } else {
            let mut kept = HashSet::new();
            let mut failed = None;
            let mut keep = |entry: &Path| {
                let Some(filter) = filter else { return true };
                let wanted = self.keep(filter, entry, &real, path).unwrap_or_else(|e| {
                    failed.get_or_insert(e);
                    false
                });
                if wanted {
                    kept.insert(entry.to_owned());
                }
                wanted
            };
            let result = nar::dump_some(Path::new(&real), &mut hasher, &mut keep);
            if let Some(e) = failed {
                return Err(e);
            }
            result.map_err(at_path(path))?;
            Content::Copy { from: PathBuf::from(&real), only: filter.map(|_| kept) }
        };
        let method = if recursive { IngestionMethod::Recursive } else { IngestionMethod::Flat };
        let object = store_path::make_fixed_output(name, method, "sha256", &hasher.finish());
        let object: Rc<str> = object.map_err(|e| Error::new(e.to_string()))?.to_string().into();
        self.store.files.borrow_mut().insert(object.to_string(), content);
        if filter.is_none() {
            self.add_origin(&object, Path::new(&real));
        }
        Ok(object)
    }

    /// Whether a filter wants a file that is in a directory being added.
    fn keep(&self, filter: &Value, entry: &Path, real: &str, path: &str) -> R<bool> {
        let entry = entry.to_string_lossy();
        let kind = file_type(fs::symlink_metadata(&*entry).map_err(at_path(&entry))?.file_type());
        let shown = format!("{path}{}", &entry[real.len()..]);
        self.force_bool(&self.call(filter.clone(), &[Value::str(shown), Value::str(kind)], Pos::NONE)?)
    }

    /// `builtins.path` and `builtins.filterSource`
    pub fn add_source(&self, path: &str, name: &str, how: Source) -> R {
        let (mut real, mut links) = (path.to_owned(), 0);
        while let Ok(to) = fs::read_link(self.real(&real)?) {
            let dir = real.rsplit_once('/').map_or("/", |(dir, _)| dir);
            real = crate::absolute(&to.to_string_lossy(), dir);
            links += 1;
            if links > 1024 {
                return Err(Error::new(format!("too many symbolic links at '{path}'")));
            }
        }
        if let Some(expected) = how.sha256 {
            let object = fixed(name, how.recursive, &expected)?;
            let known = self.to_text(&object)?;
            let same = || self.add_path(&real, name, how.recursive, how.filter).map(|p| *p == known);
            if !Path::new(&known).exists() && !same()? {
                return Err(Error::new(format!("store path mismatch in path added from '{path}'")));
            }
            return Ok(object);
        }
        let object = self.add_path(&real, name, how.recursive, how.filter)?;
        Ok(Value::string(&*object, context(CtxElem::Opaque(object.clone()))))
    }

    /// `builtins.toFile`
    pub fn add_text(&self, name: &str, text: &Rc<crate::Str>) -> R {
        let mut refs = Vec::new();
        for elem in text.ctx.iter().flat_map(|c| c.iter()) {
            let CtxElem::Opaque(path) = elem else {
                let message = format!(
                    "files created by builtins.toFile may not reference derivations, but {name} does"
                );
                return Err(Error::new(message));
            };
            refs.push(StorePath::parse(path).map_err(|e| Error::new(e.to_string()))?);
        }
        let object = store_path::make_text(name, &hash::sha256(&text.s), &refs);
        let object: Rc<str> = object.map_err(|e| Error::new(e.to_string()))?.to_string().into();
        self.store.texts.borrow_mut().insert(object.clone(), text.clone());
        Ok(Value::string(&*object, context(CtxElem::Opaque(object.clone()))))
    }

    /// `builtins.findFile`
    pub fn find_file(&self, entries: &Value, name: &str) -> R {
        for entry in self.force_list(entries)?.iter() {
            let entry = self.force_attrs(entry, Pos::NONE)?;
            let prefix = entry.get(self.names.prefix).map(|p| self.force_plain(p)).transpose()?;
            let prefix = prefix.unwrap_or_default();
            let path = entry.get(self.names.path).ok_or_else(|| Error::new("attribute 'path' missing"))?;
            let path = self.to_text(path)?;
            let rest = match name.strip_prefix(&*prefix) {
                Some(rest) if prefix.is_empty() => rest,
                Some("") => "",
                Some(rest) if rest.starts_with('/') => &rest[1..],
                _ => continue,
            };
            if path.starts_with("flake:") || path.contains("://") || path.starts_with("channel:") {
                return Err(Error::unsupported(format!("'{path}' in the Nix search path")));
            }
            let cwd =
                || std::env::current_dir().map(|d| d.to_string_lossy().into_owned()).unwrap_or_default();
            let path = if path.starts_with('/') { path } else { crate::absolute(&path, &cwd()) };
            let path = crate::canonical(&format!("{path}/{rest}"));
            if let Ok(path) = fs::canonicalize(self.real(&path)?) {
                return Ok(Value::path(path.to_string_lossy()));
            }
        }
        if let Some(own) = name.strip_prefix("nix/") {
            return Ok(Value::path(format!("{OWN_FILES}/{own}")));
        }
        let message =
            format!("file '{name}' was not found in the Nix search path (add it using $NIX_PATH or -I)");
        Err(Error::with_code("eval.throw", message))
    }

    /// `builtins.derivationStrict`
    pub fn derivation(&self, attrs: &Value) -> R {
        let set = self.force_attrs(attrs, Pos::NONE)?;
        let find = |name: &str| set.find(Sym::new(name));
        let name = find("name").ok_or_else(|| Error::new("attribute 'name' missing"))?;
        let pos = name.pos;
        let name = self.force_plain(&name.value)?;
        self.derive(&name, &set).map_err(|e| e.during(pos, || format!("evaluating derivation '{name}'")))
    }

    fn derive(&self, name: &str, set: &crate::Attrs) -> R {
        let bad = |e: &dyn std::fmt::Display| Error::new(format!("invalid derivation '{name}': {e}"));
        store_path::validate_name(name).map_err(|e| bad(&e))?;
        let flag = |name| set.get(Sym::new(name)).map_or(Ok(false), |v| self.force_bool(v));
        let structured = flag("__structuredAttrs")?;
        let ignore_nulls = flag("__ignoreNulls")?;
        let mut json = BTreeMap::new();
        let mut drv = Derivation::default();
        let mut ctx = None;
        let mut outputs = vec!["out".to_owned()];
        let mut fixed: BTreeMap<&str, String> = BTreeMap::new();
        for a in set.by_name() {
            let key = a.name.name();
            let special = matches!(
                key,
                "builder" | "system" | "outputs" | "outputHash" | "outputHashAlgo" | "outputHashMode"
            );
            let mut add = || -> R<()> {
                if key == "__ignoreNulls" || ignore_nulls && matches!(self.force(&a.value)?, Value::Null) {
                    return Ok(());
                }
                if matches!(key, "__contentAddressed" | "__impure") && self.force_bool(&a.value)? {
                    return Err(Error::unsupported(format!("'{key}'")));
                }
                if key == "args" {
                    for arg in self.force_list(&a.value)?.iter() {
                        drv.args.push(self.variable(arg, &mut ctx)?);
                    }
                    return Ok(());
                }
                if matches!(key, "__contentAddressed" | "__impure") {
                    return Ok(());
                }
                let value = if structured {
                    if key == "__structuredAttrs" {
                        return Ok(());
                    }
                    json.insert(key.to_owned(), self.to_json(&a.value, &mut ctx)?);
                    match key {
                        "outputs" => {
                            let list = self.force_list(&a.value)?;
                            let list: Vec<_> = list.iter().map(|v| self.force_plain(v)).collect::<R<_>>()?;
                            list.join(" ")
                        }
                        "builder" => self.force_str(&a.value)?.text().into_owned(),
                        _ if special => self.force_plain(&a.value)?,
                        _ => return Ok(()),
                    }
                } else {
                    let value = self.variable(&a.value, &mut ctx)?;
                    drv.env.insert(key.to_owned(), value.clone());
                    value
                };
                match key {
                    "builder" => drv.builder = value,
                    "system" => drv.platform = value,
                    "outputs" => {
                        outputs = value.split_ascii_whitespace().map(str::to_owned).collect();
                        for (i, out) in outputs.iter().enumerate() {
                            if outputs[..i].contains(out) {
                                return Err(Error::new(format!("duplicate derivation output '{out}'")));
                            }
                        }
                        if outputs.is_empty() {
                            return Err(Error::new("derivation cannot have an empty set of outputs"));
                        }
                        if outputs.iter().any(|o| o == "drvPath") {
                            return Err(Error::new("invalid derivation output name 'drvPath'"));
                        }
                    }
                    _ if special => drop(fixed.insert(key, value)),
                    _ => {}
                }
                Ok(())
            };
            add().map_err(|e| {
                e.during(a.pos, || format!("evaluating attribute '{key}' of derivation '{name}'"))
            })?;
        }
        if structured {
            drv.env.insert("__json".into(), Json::Object(json).dump());
        }
        for elem in ctx.iter().flat_map(|c| c.iter()) {
            match elem {
                CtxElem::Opaque(path) => drop(drv.input_srcs.insert(path.to_string())),
                CtxElem::Built(path, output) => {
                    drv.input_drvs.entry(path.to_string()).or_default().insert(output.to_string());
                }
                CtxElem::Deep(path) => self.add_closure(path, &mut drv).map_err(|e| bad(&e))?,
            }
        }
        if drv.builder.is_empty() {
            return Err(Error::new("required attribute 'builder' missing"));
        }
        if drv.platform.is_empty() {
            return Err(Error::new("required attribute 'system' missing"));
        }
        if name.ends_with(".drv") {
            return Err(Error::new("derivation names are not allowed to end in '.drv'"));
        }
        let mut output = Output::default();
        if let Some(hash) = fixed.get("outputHash") {
            if outputs != ["out"] {
                return Err(Error::new("multiple outputs are not supported in fixed-output derivations"));
            }
            let mode = match fixed.get("outputHashMode").map(String::as_str) {
                None | Some("flat") => "",
                Some("recursive" | "nar") => "r:",
                Some(mode @ ("text" | "git")) => return Err(Error::unsupported(format!("'{mode}' hashing"))),
                Some(mode) => {
                    return Err(Error::new(format!("invalid value '{mode}' for 'outputHashMode' attribute")));
                }
            };
            let algo = fixed.get("outputHashAlgo").filter(|a| KNOWN.contains(&a.as_str()));
            let (algo, hash) = match algo {
                Some(algo) if hash.is_empty() => (algo.as_str(), vec![0; size(algo)]),
                _ => parse_hash(hash, algo.map(String::as_str))?,
            };
            output = Output { hash_algo: format!("{mode}{algo}"), hash: hash::hex(&hash), ..output };
        }
        for out in &outputs {
            drv.env.insert(out.clone(), String::new());
            drv.outputs.insert(out.clone(), output.clone());
        }
        let mut hasher = self.store.hasher.borrow_mut();
        let path = drv_json::complete(name, &mut drv, &mut hasher).map_err(|e| bad(&e))?.to_string();
        hasher.remember(&path, &drv).map_err(|e| bad(&e))?;
        let path: Rc<str> = path.into();
        let mut result = vec![Attr {
            name: Sym::new("drvPath"),
            pos: Pos::NONE,
            value: Value::string(&*path, context(CtxElem::Deep(path.clone()))),
        }];
        for (out, output) in &drv.outputs {
            let ctx = context(CtxElem::Built(path.clone(), out.as_str().into()));
            result.push(Attr {
                name: Sym::new(out),
                pos: Pos::NONE,
                value: Value::string(&output.path, ctx),
            });
        }
        self.store.drvs.borrow_mut().insert(path, drv);
        Ok(Value::attrs(result))
    }

    /// The string that a builder gets.
    fn variable(&self, v: &Value, ctx: &mut Ctx) -> R<String> {
        let mut out = Vec::new();
        self.coerce(v, Coerce { more: true, copy: true }, &mut out, ctx)?;
        String::from_utf8(out).map_err(|_| Error::unsupported("a variable that is not UTF-8"))
    }

    /// Everything that the derivation at `path` needs, as inputs of `drv`.
    fn add_closure(&self, path: &str, drv: &mut Derivation) -> Result<(), DrvError> {
        let mut todo = vec![path.to_owned()];
        while let Some(path) = todo.pop() {
            if !drv.input_srcs.insert(path.clone()) || !path.ends_with(".drv") {
                continue;
            }
            let known = self.store.drvs.borrow().get(&*path).cloned();
            let input = known.map_or_else(|| store::read_drv(&path), Ok)?;
            let outputs = drv.input_drvs.entry(path).or_default();
            outputs.extend(input.outputs.into_keys());
            todo.extend(input.input_drvs.into_keys());
            todo.extend(input.input_srcs);
        }
        Ok(())
    }

    fn output_path(&self, drv: &str, output: &str) -> Option<Rc<str>> {
        let path = self.store.drvs.borrow().get(drv)?.outputs.get(output)?.path.clone();
        (!path.is_empty()).then(|| path.into())
    }

    /// All derivations and files so far that Nix would have written to the
    /// store.
    pub fn evaluated(&self) -> Evaluated {
        let drvs =
            self.store.drvs.borrow().iter().map(|(path, drv)| (path.to_string(), drv.clone())).collect();
        Evaluated { drvs, files: self.files() }
    }

    /// The same, but of the derivations only those needed to build `drv`.
    fn evaluated_for(&self, drv: &str) -> Evaluated {
        let all = self.store.drvs.borrow();
        let (mut drvs, mut todo) = (HashMap::new(), vec![drv.to_owned()]);
        while let Some(path) = todo.pop() {
            if let Some(drv) = all.get(&*path)
                && !drvs.contains_key(&path)
            {
                todo.extend(drv.input_drvs.keys().chain(&drv.input_srcs).cloned());
                drvs.insert(path, drv.clone());
            }
        }
        Evaluated { drvs, files: self.files() }
    }

    fn files(&self) -> HashMap<String, Content> {
        let mut files = self.store.files.borrow().clone();
        for (object, real) in self.store.origins.borrow().iter().filter(|(object, real)| ***object != **real)
        {
            let content = match self.store.built.borrow().get(object) {
                None => Content::Copy { from: real.into(), only: None },
                Some(info) => {
                    let others = info.references.iter().filter(|r| **r != info.store_path);
                    let (from, references) = (real.into(), others.cloned().collect());
                    Content::Stored { from, info: Box::new(info.clone()), references }
                }
            };
            files.entry(object.to_string()).or_insert(content);
        }
        for (object, text) in self.store.texts.borrow().iter() {
            let paths = text.ctx.iter().flat_map(|c| c.iter()).filter_map(|elem| match elem {
                CtxElem::Opaque(path) => StorePath::parse(path).ok(),
                _ => None,
            });
            let content = Content::Text { text: text.s.to_vec(), references: paths.collect() };
            files.insert(object.to_string(), content);
        }
        files
    }
}

/// How `Eval::add_source` adds a path.
pub struct Source<'v> {
    pub recursive: bool,
    pub filter: Option<&'v Value>,
    pub sha256: Option<Vec<u8>>,
}

const KNOWN: [&str; 4] = ["md5", "sha1", "sha256", "sha512"];

/// Of a digest, in bytes.
fn size(algo: &str) -> usize {
    match algo {
        "md5" => 16,
        "sha1" => 20,
        "sha512" => 64,
        _ => 32,
    }
}

/// Of `sha256:…`, `sha256-…`, or a bare hash of the given algorithm.
pub fn parse_hash<'h>(text: &'h str, algo: Option<&'h str>) -> R<(&'h str, Vec<u8>)> {
    let bad = |what: &str| Error::new(format!("hash '{text}' {what}"));
    let (named, sri, rest) = match (text.split_once(':'), text.split_once('-')) {
        (Some((algo, rest)), _) => (Some(algo), false, rest),
        (None, Some((algo, rest))) => (Some(algo), true, rest),
        (None, None) => (None, false, text),
    };
    let algo = match (named, algo) {
        (Some(named), _) if !KNOWN.contains(&named) => {
            return Err(Error::new(format!("unknown hash algorithm '{named}'")));
        }
        (Some(named), Some(algo)) if named != algo => return Err(bad(&format!("should have type '{algo}'"))),
        (Some(algo), _) | (None, Some(algo)) => algo,
        (None, None) => return Err(bad("does not include a type")),
    };
    let size = size(algo);
    let hash = match rest.len() {
        _ if sri => base64::decode_lenient(rest),
        n if n == size * 2 => hash::from_hex(rest),
        n if n == (size * 8).div_ceil(5) => nixbase32::decode(rest),
        n if n == size.div_ceil(3) * 4 => base64::decode_lenient(rest),
        _ => return Err(bad(&format!("has wrong length for hash algorithm '{algo}'"))),
    };
    let hash = hash.filter(|h| h.len() == size).ok_or_else(|| bad("is invalid"))?;
    Ok((algo, hash))
}

/// The path of something with a known SHA-256, of its NAR or its contents.
pub fn fixed(name: &str, recursive: bool, sha256: &[u8]) -> R {
    let method = if recursive { IngestionMethod::Recursive } else { IngestionMethod::Flat };
    let object = store_path::make_fixed_output(name, method, "sha256", sha256);
    let object: Rc<str> = object.map_err(|e| Error::new(e.to_string()))?.to_string().into();
    Ok(Value::string(&*object, context(CtxElem::Opaque(object.clone()))))
}

/// `builtins.convertHash`
pub fn format_hash(algo: &str, hash: &[u8], format: &str) -> R<String> {
    Ok(match format {
        "base16" => hash::hex(hash),
        "nix32" | "base32" => nixbase32::encode(hash),
        "base64" => base64::encode(hash),
        "sri" => format!("{algo}-{}", base64::encode(hash)),
        _ => return Err(Error::new(format!("unknown hash format '{format}'"))),
    })
}

/// `builtins.placeholder`
pub fn placeholder(output: &str) -> String {
    format!("/{}", nixbase32::encode(&hash::sha256(format!("nix-output:{output}"))))
}
