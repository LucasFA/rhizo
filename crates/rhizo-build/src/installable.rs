//! Installables: attributes of flakes (`nixpkgs#hello^out,man`) and `.drv`
//! files, evaluated by rhizo itself.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;

use rhizo_core::evaluated::Evaluated;
use rhizo_core::flake_lock::{self, LockFile};
use rhizo_core::flake_ref::{self, Attrs};
use rhizo_core::json::Json;
use rhizo_core::store::read_drv;
use rhizo_core::{Derivation, DrvError, StorePath, hash, nixbase32};
use rhizo_eval::{Change, Error, Eval, Options, Relocked, Resolved, Source, Sources, Update, Value};

use crate::host::{self, Target};
use crate::index::{parse_attr, show_attr};
use crate::resolve::{self, Registries};
use crate::{BuildError, git, source};

const STORE_DIR: &str = "/nix/store/";

/// The system that packages are for unless another is named, such as
/// `x86_64-linux`: this one, or what Nix is configured to build for.
pub fn system() -> String {
    resolve::setting("system").unwrap_or_else(|| Options::default().system)
}

/// Gets the sources that a lock file names.
pub fn fetcher() -> Option<Arc<dyn Sources>> {
    Some(Arc::new(Kept))
}

struct Kept;

impl Sources for Kept {
    fn fetch(&self, locked: &Attrs) -> Result<PathBuf, String> {
        source::directory().and_then(|dir| source::fetch(locked, &dir)).map_err(|e| e.to_string())
    }

    fn resolve(&self, reference: &Attrs, registries: Registries) -> Result<Resolved, String> {
        let found = source::directory().and_then(|dir| resolve::lock(reference, registries, &dir));
        let found = found.map_err(|e| e.to_string())?;
        Ok(Resolved { locked: found.locked, path: found.path, dir: found.dir })
    }

    fn file(&self, url: &str, sha256: Option<&[u8]>) -> Result<PathBuf, String> {
        source::directory().and_then(|dir| resolve::file(url, sha256, &dir)).map_err(|e| e.to_string())
    }
}

/// Installables that were evaluated, and all that Nix would have written to
/// its store for that.
pub struct Instances {
    pub targets: Vec<Target>,
    pub evaluated: Evaluated,
    /// Where each installable is from.
    pub origins: Vec<Origin>,
    /// Sources that `evaluated` refers to.
    _flakes: Vec<source::Flake>,
}

pub struct Origin {
    /// The installable, so that it means the same from every directory.
    pub installable: String,
    /// The flake with its revision or hash, if it is a flake.
    pub locked: Option<String>,
}

impl Origin {
    fn new(installable: &str, flake: Option<&source::Flake>) -> Self {
        let mut origin = Self { installable: installable.to_owned(), locked: None };
        let Some(flake) = flake else { return origin };
        origin.locked = flake_ref::to_url(&flake.locked);
        let end = installable.find(['#', '^']).unwrap_or(installable.len());
        let (reference, rest) = installable.split_at(end);
        let scheme = if reference.starts_with("path:") { "path:" } else { "" };
        let is_path = flake_ref::parse(reference, true)
            .is_ok_and(|attrs| attrs.get("type").and_then(Json::as_str) == Some("path"));
        if let (true, Some(here)) = (is_path, &flake.here) {
            // A path that ends with a slash loses it.
            let here = here.components().collect::<PathBuf>();
            origin.installable = format!("{scheme}{}{rest}", here.display());
        }
        origin
    }
}

impl Instances {
    /// A derivation from the evaluation, or else from the host store.
    pub fn derivation(&self, path: &str) -> Result<Derivation, DrvError> {
        self.evaluated.drvs.get(path).map_or_else(|| read_drv(path), |drv| Ok(drv.clone()))
    }
}

/// What to build for installables, which are as for [`host::resolve`]. `build`
/// builds what the evaluation imports. What rhizo cannot evaluate yet is left
/// to the host's Nix.
pub fn instantiate(installables: &[&str], build: Option<rhizo_eval::Build>) -> Result<Instances, BuildError> {
    let system = system();
    evaluate(installables, build, true, |eval, flake, path, outputs| {
        let what = if path.is_empty() { "the default package".to_owned() } else { show_attr(path) };
        Ok(vec![target_of(eval, &in_flake(eval, flake, path, &system)?, outputs, &what)?])
    })
}

/// Evaluates installables. `find` gets the value of a flake, the attribute
/// path and the outputs of each, and says what to build. With `or_nix`, the
/// host's Nix does so for what rhizo cannot evaluate.
pub fn evaluate(
    installables: &[&str],
    build: Option<rhizo_eval::Build>,
    or_nix: bool,
    mut find: impl FnMut(&Eval, &Value, &[String], Option<&str>) -> Result<Vec<Target>, Box<Error>> + Send,
) -> Result<Instances, BuildError> {
    let mut flakes = Vec::new();
    let mut targets = Vec::new();
    let mut origins = Vec::new();
    for installable in installables {
        let (reference, outputs) = match installable.rsplit_once('^') {
            Some((reference, outputs)) => (reference, Some(outputs)),
            None => (*installable, None),
        };
        if reference.starts_with(STORE_DIR) {
            if !or_nix {
                return Err(BuildError::Usage(format!("{installable} is not a flake")));
            }
            targets.push(Ok(host::resolve(installable)?));
            origins.push(Origin::new(installable, None));
            continue;
        }
        let (flake, attr) = reference.split_once('#').unwrap_or((reference, ""));
        let path = if attr.is_empty() { Some(Vec::new()) } else { parse_attr(attr) };
        let path = path.ok_or_else(|| BuildError::Usage(format!("{attr:?} is not an attribute path")))?;
        match source::find(flake, &source::directory()?) {
            Ok(flake) => flakes.push(flake),
            Err(BuildError::Eval { code: "eval.unsupported", message }) if or_nix => {
                eprintln!("rhizo: leaving {installable} to nix: {message}");
                targets.push(Ok(host::resolve(installable)?));
                origins.push(Origin::new(installable, None));
                continue;
            }
            Err(e) => return Err(e),
        }
        origins.push(Origin::new(installable, flakes.last()));
        targets.push(Err((flakes.len() - 1, path, outputs, *installable)));
    }
    let options = Options { pure: true, fetch: fetcher(), build, ..Options::default() };
    let (targets, evaluated) = rhizo_eval::run(options, |eval| {
        let mut all = Vec::new();
        for target in targets {
            let (flake, path, outputs, installable): (usize, Vec<String>, Option<&str>, &str) = match target {
                Ok(target) => {
                    all.push(target);
                    continue;
                }
                Err(todo) => todo,
            };
            match flake_value(eval, &flakes[flake]).and_then(|v| find(eval, &v, &path, outputs)) {
                Ok(found) => all.extend(found),
                Err(e) if or_nix && matches!(e.code, "eval.unsupported" | "eval.ifd") => {
                    eprintln!("rhizo: leaving {installable} to nix: {}", e.message);
                    all.push(host::resolve(installable)?);
                }
                Err(e) => return Err(BuildError::Eval { code: e.code, message: eval.explain(&e) }),
            }
        }
        Ok::<_, BuildError>((all, eval.evaluated()))
    })?;
    Ok(Instances { targets, evaluated, origins, _flakes: flakes })
}

/// The derivation and the outputs that `nix build` would choose.
fn target_of(eval: &Eval, v: &Value, outputs: Option<&str>, what: &str) -> Result<Target, Box<Error>> {
    let not_one = || Error::new(format!("{what} is not a derivation"));
    let drv_path = eval.derivation_path(v)?.ok_or_else(not_one)?;
    let outputs = match outputs {
        Some("*") => BTreeSet::new(),
        Some(outputs) => outputs.split(',').map(str::to_owned).collect(),
        None => default_outputs(eval, v)?,
    };
    Ok(Target { drv_path: StorePath::parse(&drv_path).map_err(|e| Error::new(e.to_string()))?, outputs })
}

fn default_outputs(eval: &Eval, v: &Value) -> Result<BTreeSet<String>, Box<Error>> {
    // `openssl.dev` has it, and the `meta` of all of `openssl`.
    let mut outputs: BTreeSet<String> = BTreeSet::new();
    if let Some(specified) = eval.select_path(v, &["outputSpecified"])? {
        if eval.force_bool(&specified)?
            && let Some(name) = eval.select_path(v, &["outputName"])?
        {
            outputs.insert(eval.to_text(&name)?);
        }
    } else if let Some(names) = eval.select_path(v, &["meta", "outputsToInstall"])? {
        outputs = eval.strings(&names)?;
    }
    if outputs.is_empty() {
        outputs.insert("out".to_owned());
    }
    Ok(outputs)
}

fn source_of(flake: &source::Flake) -> Source {
    Source { store_path: flake.store_path.clone(), path: flake.path.clone(), locked: flake.locked.clone() }
}

fn lock_text(flake: &source::Flake) -> Result<Option<String>, Box<Error>> {
    let file = flake.path.join(&flake.dir).join("flake.lock");
    match std::fs::read_to_string(&file) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(Error::new(format!("{}: {e}", file.display()))),
    }
}

/// The outputs, inputs and so on of a flake.
pub fn flake_value(eval: &Eval, flake: &source::Flake) -> Result<Value, Box<Error>> {
    eval.flake(&source_of(flake), &flake.dir, effective_lock(eval, flake)?.as_deref())
}

/// The lock file that a flake has. If that is not up to date, and nobody here
/// can change it for good, one that is.
fn effective_lock(eval: &Eval, flake: &source::Flake) -> Result<Option<String>, Box<Error>> {
    let text = lock_text(flake)?;
    if flake.here.is_some() {
        return Ok(text);
    }
    match eval.flake(&source_of(flake), &flake.dir, text.as_deref()) {
        Err(e) if e.code == "eval.flake-lock" => {
            eprintln!(
                "rhizo: using inputs as they are now, because {}",
                e.message.replace("; `rhizo flake lock` updates it", "")
            );
            Ok(Some(relock(eval, flake, &Update::default())?.lock.show()))
        }
        // Other mistakes in it are better explained later.
        _ => Ok(text),
    }
}

/// A flake together with what its inputs are, so that evaluating it again
/// gives the same.
pub struct Pinned {
    flake: source::Flake,
    lock: Option<String>,
}

impl Pinned {
    /// A flake without inputs.
    pub(crate) fn new(flake: source::Flake) -> Pinned {
        Pinned { flake, lock: None }
    }

    pub fn find(reference: &str) -> Result<Pinned, BuildError> {
        let flake = source::find(reference, &source::directory()?)?;
        let options = Options { pure: true, fetch: fetcher(), ..Options::default() };
        let lock = rhizo_eval::run(options, |eval| {
            effective_lock(eval, &flake)
                .map_err(|e| BuildError::Eval { code: e.code, message: eval.explain(&e) })
        })?;
        Ok(Pinned { flake, lock })
    }

    pub fn value(&self, eval: &Eval) -> Result<Value, Box<Error>> {
        eval.flake(&source_of(&self.flake), &self.flake.dir, self.lock.as_deref())
    }

    /// Its locked reference.
    pub fn url(&self) -> String {
        let mut attrs = self.flake.locked.clone();
        if !self.flake.dir.is_empty() {
            attrs.insert("dir".into(), Json::String(self.flake.dir.clone()));
        }
        flake_ref::to_url(&attrs).unwrap_or_else(|| Json::Object(attrs).dump())
    }

    /// The text of its lock file.
    pub fn lock(&self) -> Option<&str> {
        self.lock.as_deref()
    }

    pub fn rev(&self) -> Option<String> {
        self.flake.locked.get("rev").and_then(Json::as_str).map(str::to_owned)
    }

    /// Two flakes with the same one evaluate to the same.
    pub fn fingerprint(&self) -> String {
        // Where the source comes from has no influence, but a program can see
        // the rest.
        let mut json = self.to_json();
        if let Json::Object(all) = &mut json {
            all.remove("path");
            if let Some(Json::Object(locked)) = all.get_mut("locked") {
                locked.retain(|key, _| !matches!(key.as_str(), "url" | "path" | "owner" | "repo" | "type"));
            }
        }
        nixbase32::encode(&hash::sha256(json.dump()))
    }

    /// For another process, while this one has it.
    pub fn to_json(&self) -> Json {
        let text = |s: &str| Json::String(s.to_owned());
        Json::Object(BTreeMap::from([
            ("path".to_owned(), text(&self.flake.path.to_string_lossy())),
            ("storePath".to_owned(), text(&self.flake.store_path)),
            ("locked".to_owned(), Json::Object(self.flake.locked.clone())),
            ("dir".to_owned(), text(&self.flake.dir)),
            ("lock".to_owned(), self.lock.as_deref().map_or(Json::Null, text)),
        ]))
    }

    pub fn from_json(json: &Json) -> Option<Pinned> {
        let text = |key: &str| json.get(key)?.as_str().map(str::to_owned);
        let locked = json.get("locked")?.as_object()?.clone();
        let flake = source::Flake::known(text("path")?.into(), text("storePath")?, locked, text("dir")?);
        Some(Pinned { flake, lock: text("lock") })
    }
}

/// The lock file that a flake should have.
pub fn relock(eval: &Eval, flake: &source::Flake, update: &Update) -> Result<Relocked, Box<Error>> {
    let bad_lock = |e: flake_lock::LockError| Error::with_code("eval.flake-lock", e.to_string());
    let old = lock_text(flake)?.map(|text| LockFile::parse(&text)).transpose().map_err(bad_lock)?;
    let resolve = |attrs: &Attrs| Kept.resolve(attrs, Registries::Global);
    eval.lock(&source_of(flake), &flake.dir, old.as_ref(), update, Some(&resolve))
}

/// Brings the `flake.lock` of a flake on this computer up to date, or with
/// `dry_run` only says what would change.
pub fn write_lock(reference: &str, update: &Update, dry_run: bool) -> Result<Locking, BuildError> {
    let flake = source::find(reference, &source::directory()?)?;
    let Some(here) = &flake.here else {
        return Err(BuildError::Usage(format!("{reference} is not on this computer")));
    };
    let options = Options { pure: true, fetch: fetcher(), ..Options::default() };
    let relocked = rhizo_eval::run(options, |eval| {
        relock(eval, &flake, update).map_err(|e| BuildError::Eval { code: e.code, message: eval.explain(&e) })
    })?;
    // What only this computer has now, nobody else can get.
    for (name, node) in &relocked.lock.nodes {
        let is_dirty = |locked: &Attrs| {
            locked.contains_key("dirtyRev")
                || !(locked.contains_key("rev") || locked["type"].as_str() != Some("git"))
        };
        if node.locked.as_ref().is_some_and(is_dirty) {
            let message = format!("the input '{name}' has changes that are not committed");
            return Err(BuildError::Eval { code: "eval.flake-lock", message });
        }
    }
    let file = here.join("flake.lock");
    let text = relocked.lock.show();
    let before = match std::fs::read_to_string(&file) {
        Ok(text) => Some(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };
    // A flake without inputs needs none.
    let is_needed = before.is_some() || relocked.lock.nodes.len() > 1 || !relocked.changes.is_empty();
    let changed = is_needed && before.as_deref() != Some(&*text);
    if changed && !dry_run {
        let new = here.join(format!(".flake.lock-{}", std::process::id()));
        std::fs::write(&new, text)?;
        std::fs::rename(&new, &file)?;
        // Nix, and `source::find`, only see files that Git knows of.
        if before.is_none() && here.ancestors().any(|dir| dir.join(".git").exists()) {
            git::git(&["add", "--intent-to-add", "--force", "--", "flake.lock"], here)?;
        }
    }
    Ok(Locking { file, changed, changes: relocked.changes, warnings: relocked.warnings })
}

/// What [`write_lock`] did.
pub struct Locking {
    pub file: PathBuf,
    pub changed: bool,
    pub changes: Vec<Change>,
    pub warnings: Vec<String>,
}

pub fn missing(attr: &str) -> Box<Error> {
    Error::with_code("eval.no-attribute", format!("there is no attribute '{attr}'"))
}

/// Where `nix eval` looks for an attribute of a flake.
pub fn in_flake(eval: &Eval, flake: &Value, path: &[String], system: &str) -> Result<Value, Box<Error>> {
    let mut places: Vec<Vec<&str>> = Vec::new();
    let path: Vec<&str> = path.iter().map(String::as_str).collect();
    if path.is_empty() {
        places.extend([vec!["packages", system, "default"], vec!["defaultPackage", system]]);
    } else {
        for set in ["packages", "legacyPackages"] {
            places.push([&[set, system], &path[..]].concat());
        }
        places.push(path);
    }
    let outputs = eval.select_path(flake, &["outputs"])?.expect("a flake has them");
    for place in &places {
        if let Some(v) = eval.select_path(&outputs, place)? {
            return Ok(v);
        }
    }
    let places: Vec<_> = places.iter().map(|place| place.join(".")).collect();
    Err(missing(&places.join("' or '")))
}
