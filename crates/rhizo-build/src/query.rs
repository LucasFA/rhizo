//! Closure queries over whatever knows about store paths: a store root, the
//! host's store, and a binary cache, asked in that order. Nothing is
//! downloaded except narinfos, so the closure of a package that is not
//! installed anywhere can still be explored (objectives G7).

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use rhizo_cache::BinaryCache;
use rhizo_cache::CacheError;
use rhizo_cache::keys::{PublicKey, trusted_signers};
use rhizo_core::StorePath;
use rhizo_core::graph::Graph;
use rhizo_core::narinfo::NarInfo;

use rhizo_core::store_root::StoreRoot;

use crate::host::Target;
use crate::index::{self, Entry, Index};
use crate::installable::{self, Instances, Pinned};
use crate::{BuildError, host, import};

/// Answers for a layer of paths, one per path asked.
type Fetch<'f> = dyn Fn(&[StorePath]) -> Result<Vec<Option<NarInfo>>, BuildError> + 'f;

/// Where a path's metadata came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    StoreRoot,
    Host,
    Cache,
}

impl Source {
    pub fn as_str(self) -> &'static str {
        match self {
            Source::StoreRoot => "store-root",
            Source::Host => "host",
            Source::Cache => "cache",
        }
    }
}

pub struct Sources<'a> {
    pub store: Option<&'a StoreRoot>,
    /// Ask the host's Nix store (through `nix path-info`).
    pub host: bool,
    pub cache: Option<(&'a BinaryCache, &'a [PublicKey])>,
    found: RefCell<BTreeMap<StorePath, Source>>,
}

impl<'a> Sources<'a> {
    pub fn new(
        store: Option<&'a StoreRoot>,
        host: bool,
        cache: Option<(&'a BinaryCache, &'a [PublicKey])>,
    ) -> Self {
        Self { store, host, cache, found: RefCell::default() }
    }

    /// Which source answered for `p`, once it has been fetched.
    pub fn source(&self, p: &StorePath) -> Option<Source> {
        self.found.borrow().get(p).copied()
    }

    /// Answers for a layer of paths, asking each source only about what the
    /// ones before it didn't know. Paths from the cache must be signed by
    /// one of its trusted keys.
    pub fn fetch(&self, layer: &[StorePath]) -> Result<Vec<Option<NarInfo>>, BuildError> {
        let mut answers: Vec<Option<NarInfo>> = vec![None; layer.len()];
        let mut found = self.found.borrow_mut();
        let mut ask =
            |source: Source, answers: &mut Vec<Option<NarInfo>>, f: &Fetch| -> Result<(), BuildError> {
                let idx: Vec<usize> = (0..layer.len()).filter(|&i| answers[i].is_none()).collect();
                if idx.is_empty() {
                    return Ok(());
                }
                let asked: Vec<StorePath> = idx.iter().map(|&i| layer[i].clone()).collect();
                for (i, info) in idx.into_iter().zip(f(&asked)?) {
                    if info.is_some() {
                        found.insert(layer[i].clone(), source);
                    }
                    answers[i] = info;
                }
                Ok(())
            };
        if let Some(store) = self.store {
            ask(Source::StoreRoot, &mut answers, &|ps| Ok(ps.iter().map(|p| store.info(p)).collect()))?;
        }
        if self.host {
            ask(Source::Host, &mut answers, &host::path_infos)?;
        }
        if let Some((cache, keys)) = self.cache {
            ask(Source::Cache, &mut answers, &|ps| {
                let infos = cache.narinfos(ps)?;
                for info in infos.iter().flatten() {
                    if trusted_signers(info, keys).is_empty() {
                        return Err(CacheError::Untrusted { path: info.store_path.to_string() }.into());
                    }
                }
                Ok(infos)
            })?;
        }
        Ok(answers)
    }

    /// The reference graph of the closure of `roots`. Paths no source knows
    /// (outputs nobody has built yet) are in [`Graph::missing`].
    pub fn graph(&self, roots: &[StorePath]) -> Result<Graph, BuildError> {
        Graph::load(roots, |layer| self.fetch(layer))
    }
}

/// The store paths an installable stands for:
/// - a store path, or a path inside one, or a symlink to one (`./result`);
/// - a `.drv` path with optional `^outputs`, or a flake reference
///   (`nixpkgs#hello`), meaning the outputs `rhizo build` would realise.
///
/// A flake reference is looked up in the output-path index if there is one
/// for that flake, and evaluated otherwise.
pub fn roots(installable: &str) -> Result<Vec<StorePath>, BuildError> {
    let plain = !installable.contains('^') && !installable.ends_with(".drv");
    if plain && (installable.starts_with('/') || Path::new(installable).exists()) {
        let real = std::fs::canonicalize(installable).unwrap_or_else(|_| installable.into());
        let rest = real.strip_prefix("/nix/store").map_err(|_| {
            BuildError::Usage(format!("{installable} is not in /nix/store ({})", real.display()))
        })?;
        let base = rest.components().next().map(|c| c.as_os_str().to_string_lossy().into_owned());
        let base = base.ok_or_else(|| BuildError::Usage(format!("{installable} is /nix/store itself")))?;
        return Ok(vec![StorePath::from_base_name(&base).map_err(|e| BuildError::Usage(e.to_string()))?]);
    }
    if let Some(roots) = index::directory().ok().and_then(|dir| indexed_roots(&dir, installable)) {
        return Ok(roots);
    }
    evaluated_roots(installable)
}

/// [`roots`] of `flake#attr^outputs` from an index in `dir`. `None` means
/// that evaluation has to answer, if only to explain what is wrong.
pub fn indexed_roots(dir: &Path, installable: &str) -> Option<Vec<StorePath>> {
    let (flake_ref, fragment) = installable.split_once('#')?;
    let (attr, wanted) = match fragment.rsplit_once('^') {
        Some((a, outputs)) => (a, Some(outputs)),
        None => (fragment, None),
    };
    let attr = index::parse_attr(attr)?;
    // Without any index, don't spend time on resolving the flake.
    let _any = std::fs::read_dir(dir).ok()?.next()?;
    let flake = Pinned::find(flake_ref).ok()?;
    let index = Index::load(&index::file(dir, &flake, &installable::system())).ok()??;
    let Entry::Package { install, outputs } = index.get(&attr)? else { return None };
    match wanted {
        Some("*") => Some(outputs.into_values().collect()),
        Some(names) => {
            let names: BTreeSet<&str> = names.split(',').collect();
            names.into_iter().map(|n| outputs.get(n).cloned()).collect()
        }
        None => install.iter().map(|n| outputs.get(n).cloned()).collect(),
    }
}

/// [`roots`] of a `.drv` path or flake reference, by evaluating it.
pub fn evaluated_roots(installable: &str) -> Result<Vec<StorePath>, BuildError> {
    let instances = installable::instantiate(&[installable], import::by_default())?;
    outputs_of(&instances, &instances.targets[0])
}

/// The paths of the outputs that a target names.
pub fn outputs_of(instances: &Instances, target: &Target) -> Result<Vec<StorePath>, BuildError> {
    let drv = instances.derivation(&target.drv_path.to_string())?;
    let mut out = Vec::new();
    for (name, o) in &drv.outputs {
        if target.outputs.is_empty() || target.outputs.contains(name) {
            if o.path.is_empty() {
                return Err(BuildError::Unsupported(format!(
                    "{}: output {name} is content-addressed (its path is known only after building)",
                    target.drv_path
                )));
            }
            out.push(StorePath::parse(&o.path).map_err(|e| BuildError::Host(e.to_string()))?);
        }
    }
    if let Some(bad) = target.outputs.iter().find(|o| !drv.outputs.contains_key(*o)) {
        return Err(BuildError::Usage(format!("{} has no output {bad:?}", target.drv_path)));
    }
    Ok(out)
}
