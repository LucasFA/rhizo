//! Import from derivation: an evaluation needs a file that has to be built
//! first, such as Nix code that a program generates.

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use rhizo_cache::keys::{CACHE_NIXOS_ORG_KEY, PublicKey};
use rhizo_cache::{BinaryCache, CACHE_NIXOS_ORG};
use rhizo_core::StorePath;
use rhizo_core::evaluated::Evaluated;
use rhizo_core::store_root::StoreRoot;
use rhizo_eval::{Build, Error, Realised};

use crate::host::{self, Target};
use crate::realise::{self, Event, Planner};
use crate::sandbox::Sandbox;
use crate::{BuildError, cache_dir, resolve};

/// Builds in `root`, or else in a store of its own in rhizo's cache, so that
/// commands which only ask something can use it too.
pub fn builder(cache: BinaryCache, keys: Vec<PublicKey>, root: Option<PathBuf>) -> Option<Build> {
    let sandbox = OnceLock::new();
    Some(Arc::new(move |evaluated: &Evaluated, drv: &str, output: &str| {
        let detected =
            sandbox.get_or_init(|| host::settings().and_then(Sandbox::detect).map_err(|e| e.to_string()));
        if resolve::setting("allow-import-from-derivation").as_deref() == Some("false") {
            let message = format!("{drv} has to be built, but allow-import-from-derivation is off");
            return Err(Error::with_code("eval.no-import", message));
        }
        let sandbox = detected.as_ref().map_err(|e| {
            Error::with_code("eval.ifd", format!("{drv} has to be built first, but not by rhizo: {e}"))
        })?;
        build(&cache, &keys, root.as_deref(), sandbox, evaluated, drv, output)
            .map_err(|e| Error::with_code(e.code(), e.to_string()))
    }))
}

/// [`builder`] with cache.nixos.org, in rhizo's cache.
pub fn by_default() -> Option<Build> {
    let key = PublicKey::parse(CACHE_NIXOS_ORG_KEY).expect("a valid key");
    builder(BinaryCache::with_client(CACHE_NIXOS_ORG, crate::resolve::client()), vec![key], None)
}

fn build(
    cache: &BinaryCache,
    keys: &[PublicKey],
    root: Option<&Path>,
    sandbox: &Sandbox,
    evaluated: &Evaluated,
    drv: &str,
    output: &str,
) -> Result<Vec<Realised>, BuildError> {
    let parse = |path: &str| StorePath::parse(path).map_err(|e| BuildError::Host(e.to_string()));
    let known = evaluated.drvs.get(drv).and_then(|d| d.outputs.get(output));
    if let Some(known) = known.filter(|known| Path::new(&known.path).exists())
        && let Some(found) = in_host(parse(&known.path)?)?
    {
        return Ok(found);
    }
    let store = StoreRoot::new(root.map_or_else(|| cache_dir("store"), |root| Ok(root.to_owned()))?);
    let mut planner = Planner::new(cache, keys, &store, sandbox, evaluated);
    planner.add_target(&Target { drv_path: parse(drv)?, outputs: BTreeSet::from([output.to_owned()]) })?;
    let plan = planner.finish();
    // The evaluation waits, so there are CPUs for this.
    let jobs = std::thread::available_parallelism().map_or(1, |n| n.get());
    realise::apply(cache, &store, sandbox, &plan, jobs.div_ceil(2), |event| {
        if let Event::Building { drv } = event {
            eprintln!("rhizo: building {drv} for the evaluation");
        }
    })?;
    let roots = plan.targets.iter().flat_map(|(_, outputs)| outputs.values());
    let realised = |path: StorePath| {
        let info = store.info(&path).ok_or_else(|| BuildError::Host(format!("{path} is not valid")))?;
        Ok(Realised { real: store.real_path(&path), info })
    };
    store.closure(roots)?.into_iter().map(realised).collect()
}

/// The closure of `path` in the host store, if that has it.
fn in_host(path: StorePath) -> Result<Option<Vec<Realised>>, BuildError> {
    let mut seen = HashSet::from([path.clone()]);
    let (mut todo, mut found) = (vec![path], Vec::new());
    while !todo.is_empty() {
        let Some(infos) = host::path_infos(&todo)?.into_iter().collect::<Option<Vec<_>>>() else {
            return Ok(None);
        };
        todo =
            infos.iter().flat_map(|i| &i.references).filter(|r| seen.insert((*r).clone())).cloned().collect();
        found.extend(
            infos.into_iter().map(|info| Realised { real: info.store_path.to_string().into(), info }),
        );
    }
    Ok(Some(found))
}
