//! Installables: attributes of flakes (`nixpkgs#hello^out,man`) and `.drv`
//! files, evaluated by rhizo itself.

use std::collections::BTreeSet;
use std::sync::Arc;

use rhizo_core::evaluated::Evaluated;
use rhizo_core::store::read_drv;
use rhizo_core::{Derivation, DrvError, StorePath};
use rhizo_eval::{Error, Eval, Options, Source, Value};

use crate::host::{self, Target};
use crate::index::parse_attr;
use crate::{BuildError, source};

const STORE_DIR: &str = "/nix/store/";

/// Gets the sources that a lock file names.
pub fn fetcher() -> Option<rhizo_eval::Fetch> {
    Some(Arc::new(|locked| {
        source::directory().and_then(|dir| source::fetch(locked, &dir)).map_err(|e| e.to_string())
    }))
}

/// Installables that were evaluated, and all that Nix would have written to
/// its store for that.
pub struct Instances {
    pub targets: Vec<Target>,
    pub evaluated: Evaluated,
    /// Sources that `evaluated` refers to.
    _flakes: Vec<source::Flake>,
}

impl Instances {
    /// A derivation from the evaluation, or else from the host store.
    pub fn derivation(&self, path: &str) -> Result<Derivation, DrvError> {
        self.evaluated.drvs.get(path).map_or_else(|| read_drv(path), |drv| Ok(drv.clone()))
    }
}

/// What to build for installables, which are as for [`host::resolve`]. What
/// rhizo cannot evaluate yet is left to the host's Nix.
pub fn instantiate(installables: &[&str]) -> Result<Instances, BuildError> {
    let mut flakes = Vec::new();
    let mut targets = Vec::new();
    for installable in installables {
        let (reference, outputs) = match installable.rsplit_once('^') {
            Some((reference, outputs)) => (reference, Some(outputs)),
            None => (*installable, None),
        };
        if reference.starts_with(STORE_DIR) {
            targets.push(Ok(host::resolve(installable)?));
            continue;
        }
        let (flake, attr) = reference.split_once('#').unwrap_or((reference, ""));
        let path = if attr.is_empty() { Some(Vec::new()) } else { parse_attr(attr) };
        let path = path.ok_or_else(|| BuildError::Usage(format!("{attr:?} is not an attribute path")))?;
        flakes.push(source::find(flake, &source::directory()?)?);
        targets.push(Err((flakes.len() - 1, path, outputs, *installable)));
    }
    let options = Options { pure: true, fetch: fetcher(), ..Options::default() };
    let system = options.system.clone();
    let (targets, evaluated) = rhizo_eval::run(options, |eval| {
        let resolve = |target| {
            let (flake, path, outputs, installable): (usize, Vec<String>, Option<&str>, &str) = match target {
                Ok(target) => return Ok(target),
                Err(todo) => todo,
            };
            let found = flake_value(eval, &flakes[flake]).and_then(|root| {
                target_of(eval, &in_flake(eval, &root, &path, &system)?, outputs, installable)
            });
            match found {
                Err(e) if matches!(e.code, "eval.unsupported" | "eval.ifd") => {
                    eprintln!("rhizo: leaving {installable} to nix: {}", e.message);
                    host::resolve(installable)
                }
                found => found.map_err(|e| BuildError::Eval { code: e.code, message: eval.explain(&e) }),
            }
        };
        let targets = targets.into_iter().map(resolve).collect::<Result<_, _>>()?;
        Ok::<_, BuildError>((targets, eval.evaluated()))
    })?;
    Ok(Instances { targets, evaluated, _flakes: flakes })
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

/// The outputs, inputs and so on of a flake.
pub fn flake_value(eval: &Eval, flake: &source::Flake) -> Result<Value, Box<Error>> {
    let source = Source {
        store_path: flake.store_path.clone(),
        path: flake.path.clone(),
        locked: flake.locked.clone(),
    };
    let lock = flake.path.join(&flake.dir).join("flake.lock");
    let lock = match std::fs::read_to_string(&lock) {
        Ok(text) => Some(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(Error::new(format!("{}: {e}", lock.display()))),
    };
    eval.flake(&source, &flake.dir, lock.as_deref())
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
