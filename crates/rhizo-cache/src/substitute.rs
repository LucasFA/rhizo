//! Substitution: copying store paths and their closures from a binary
//! cache into a [`StoreRoot`].
//!
//! The work is split in two, as the objectives' G3 asks: [`plan`] resolves the
//! closure and checks every signature without changing anything, and
//! [`apply`] (or [`install`], one path at a time) carries a plan out.

use std::collections::BTreeSet;

use rhizo_core::StorePath;
use rhizo_core::nar;
use rhizo_core::narinfo::NarInfo;
pub use rhizo_core::store_root::StoreRoot;

use crate::keys::{PublicKey, trusted_signers};
use crate::{BinaryCache, CacheError};

/// What a substitution will do.
#[derive(Debug, Clone, Default)]
pub struct Plan {
    /// Paths to download, dependencies first.
    pub fetch: Vec<Planned>,
    /// Paths of the closure that are already valid.
    pub present: Vec<StorePath>,
}

#[derive(Debug, Clone)]
pub struct Planned {
    pub info: NarInfo,
    /// The trusted keys that signed it (at least one).
    pub signers: Vec<String>,
}

impl Plan {
    /// Total compressed download size, when the cache reports it.
    pub fn download_size(&self) -> Option<u64> {
        self.fetch.iter().map(|p| p.info.file_size).sum()
    }

    pub fn nar_size(&self) -> u64 {
        self.fetch.iter().map(|p| p.info.nar_size).sum()
    }
}

/// Resolves the closure of `roots` against `cache`, checking signatures,
/// without writing anything. Fails with [`CacheError::NotFound`] if any path
/// of the closure is missing from the cache.
pub fn plan(
    cache: &BinaryCache,
    keys: &[PublicKey],
    store: &StoreRoot,
    roots: &[StorePath],
) -> Result<Plan, CacheError> {
    let mut plan = Plan::default();
    let mut seen = BTreeSet::new();
    // Iterative post-order DFS, so dependencies come before dependents.
    enum Step {
        Visit(StorePath),
        Emit(Box<Planned>),
    }
    let mut stack: Vec<Step> = roots.iter().rev().cloned().map(Step::Visit).collect();
    while let Some(step) = stack.pop() {
        match step {
            Step::Emit(p) => plan.fetch.push(*p),
            Step::Visit(path) => {
                if !seen.insert(path.clone()) {
                    continue;
                }
                if store.is_valid(&path) {
                    plan.present.push(path);
                    continue;
                }
                let info =
                    cache.narinfo(&path)?.ok_or_else(|| CacheError::NotFound { path: path.to_string() })?;
                let signers: Vec<String> =
                    trusted_signers(&info, keys).into_iter().map(str::to_owned).collect();
                if signers.is_empty() {
                    return Err(CacheError::Untrusted { path: path.to_string() });
                }
                let refs: Vec<StorePath> = info.references.iter().filter(|r| **r != path).cloned().collect();
                stack.push(Step::Emit(Box::new(Planned { info, signers })));
                stack.extend(refs.into_iter().rev().map(Step::Visit));
            }
        }
    }
    Ok(plan)
}

/// Something that happened while applying a plan.
#[derive(Debug, Clone)]
pub enum Event<'a> {
    Fetching { path: &'a StorePath, file_size: Option<u64> },
    Valid { path: &'a StorePath, nar_size: u64 },
}

/// Downloads, verifies and installs every path in `plan`, in order.
pub fn apply(
    cache: &BinaryCache,
    store: &StoreRoot,
    plan: &Plan,
    mut on_event: impl FnMut(Event<'_>),
) -> Result<(), CacheError> {
    for p in &plan.fetch {
        install(cache, store, p, &mut on_event)?;
    }
    Ok(())
}

/// Downloads, verifies and installs one planned path. Its references must
/// already be valid.
pub fn install(
    cache: &BinaryCache,
    store: &StoreRoot,
    planned: &Planned,
    mut on_event: impl FnMut(Event<'_>),
) -> Result<(), CacheError> {
    let info = &planned.info;
    let path = &info.store_path;
    if store.is_valid(path) {
        return Ok(());
    }
    store.prepare()?;
    on_event(Event::Fetching { path, file_size: info.file_size });
    let dest = store.real_path(path);
    let tmp = store.store_dir().join(format!(".rhizo-tmp-{}", path.base_name()));
    nar::remove_tree(&tmp)?;
    // Left over from an interrupted run: present on disk, never recorded.
    nar::remove_tree(&dest)?;

    let restored = cache.nar(info).and_then(|r| {
        nar::restore(r, &tmp).map_err(|e| match e.kind() {
            // A malformed NAR is bad data, not a local I/O problem.
            std::io::ErrorKind::InvalidData => {
                CacheError::Integrity { path: path.to_string(), reason: e.to_string() }
            }
            _ => CacheError::Io(e),
        })
    });
    let check = match restored {
        Ok((hash, size)) if hash == info.nar_hash && size == info.nar_size => Ok(()),
        Ok((_, size)) => Err(CacheError::Integrity {
            path: path.to_string(),
            reason: format!(
                "NAR hash mismatch (got {size} bytes, expected {} with the signed hash)",
                info.nar_size
            ),
        }),
        Err(e) => Err(e),
    };
    if let Err(e) = check {
        nar::remove_tree(&tmp)?;
        return Err(e);
    }
    std::fs::rename(&tmp, &dest)?;
    store.register(info)?;
    on_event(Event::Valid { path, nar_size: info.nar_size });
    Ok(())
}
