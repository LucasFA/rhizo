//! Substitution: copying store paths and their closures from a binary
//! cache into a [`StoreRoot`].
//!
//! The work is split in two, as the objectives' G3 asks: [`plan`] resolves the
//! closure and checks every signature without changing anything, and
//! [`apply`] carries a plan out.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::PathBuf;
use std::sync::Mutex;

use rhizo_core::StorePath;
use rhizo_core::graph::Graph;
use rhizo_core::nar;
use rhizo_core::narinfo::NarInfo;
pub use rhizo_core::store_root::StoreRoot;
use rhizo_core::tasks::{self, Task};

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
///
/// The closure is fetched a breadth-first layer at a time, each layer in
/// parallel (G6: no round trip per path). Paths already valid in `store`
/// are read from it instead.
pub fn plan(
    cache: &BinaryCache,
    keys: &[PublicKey],
    store: &StoreRoot,
    roots: &[StorePath],
) -> Result<Plan, CacheError> {
    let mut fetched: BTreeMap<StorePath, NarInfo> = BTreeMap::new();
    let graph = Graph::load(roots, |layer| {
        let (valid, absent): (Vec<&StorePath>, Vec<&StorePath>) =
            layer.iter().partition(|p| store.use_valid(p));
        let absent: Vec<StorePath> = absent.into_iter().cloned().collect();
        let mut from_cache = cache.narinfos(&absent)?.into_iter();
        let mut infos = Vec::with_capacity(layer.len());
        for p in layer {
            if valid.contains(&p) {
                infos.push(store.info(p));
                continue;
            }
            let info = from_cache.next().expect("one answer per path");
            if let Some(i) = &info {
                fetched.insert(p.clone(), i.clone());
            }
            infos.push(info);
        }
        Ok::<_, CacheError>(infos)
    })?;
    if let Some(p) = graph.missing().iter().next() {
        return Err(CacheError::NotFound { path: p.to_string() });
    }
    let mut plan = Plan::default();
    for path in graph.topo_order(roots) {
        let Some(info) = fetched.remove(&path) else {
            plan.present.push(path);
            continue;
        };
        let signers: Vec<String> = trusted_signers(&info, keys).into_iter().map(str::to_owned).collect();
        if signers.is_empty() {
            return Err(CacheError::Untrusted { path: path.to_string() });
        }
        plan.fetch.push(Planned { info, signers });
    }
    Ok(plan)
}

/// Something that happened while applying a plan.
#[derive(Debug, Clone)]
pub enum Event<'a> {
    Fetching { path: &'a StorePath, file_size: Option<u64> },
    Valid { path: &'a StorePath, nar_size: u64 },
}

/// How many paths [`apply`] downloads and unpacks at once. Beyond a few,
/// unpacking keeps the CPU busier than the network.
pub const PARALLEL_DOWNLOADS: usize = 8;

/// Downloads, verifies and installs every path in `plan`. Downloads run in
/// parallel and in any order, but each path is installed only after the
/// paths it refers to, so the valid set stays closed at every moment.
pub fn apply(
    cache: &BinaryCache,
    store: &StoreRoot,
    plan: &Plan,
    on_event: impl FnMut(Event<'_>) + Send,
) -> Result<(), CacheError> {
    store.prepare()?;
    let n = plan.fetch.len();
    // Tasks 0..n download and n..2n install.
    let index: BTreeMap<&StorePath, usize> =
        plan.fetch.iter().enumerate().map(|(i, p)| (&p.info.store_path, i)).collect();
    let mut jobs: Vec<Task> = vec![Task { after: Vec::new(), kind: 0 }; n];
    for (i, p) in plan.fetch.iter().enumerate() {
        let references = p.info.references.iter().filter(|r| **r != p.info.store_path);
        let after = references.filter_map(|r| index.get(r)).map(|r| n + r).chain([i]).collect();
        jobs.push(Task { after, kind: 1 });
    }
    let on_event = Mutex::new(on_event);
    let emit = |e: Event| (on_event.lock().expect("event callback panicked"))(e);
    let work = |t: usize| match t.checked_sub(n) {
        None => download(cache, store, &plan.fetch[t], emit),
        Some(i) => install(store, &plan.fetch[i], emit),
    };
    let result = tasks::run(&jobs, &[PARALLEL_DOWNLOADS, 1], work, || ());
    if result.is_err() {
        plan.fetch.iter().try_for_each(|p| discard(store, p))?;
    }
    result
}

fn download_dir(store: &StoreRoot, path: &StorePath) -> PathBuf {
    store.store_dir().join(format!(".rhizo-tmp-{}", path.base_name()))
}

/// Downloads and verifies one planned path, for [`install`] to put in
/// place. Does nothing if the path is valid already.
pub fn download(
    cache: &BinaryCache,
    store: &StoreRoot,
    planned: &Planned,
    on_event: impl Fn(Event<'_>),
) -> Result<(), CacheError> {
    let info = &planned.info;
    let path = &info.store_path;
    if store.is_valid(path) {
        return Ok(());
    }
    on_event(Event::Fetching { path, file_size: info.file_size });
    let tmp = download_dir(store, path);
    nar::remove_tree(&tmp)?;
    let restored = cache.nar(info).and_then(|r| {
        // The size is signed, the data is not checked yet. So don't let a
        // cache fill the disk before the hash turns out to be wrong.
        let mut limited = r.take(info.nar_size.saturating_add(1));
        let result = nar::restore(&mut limited, &tmp);
        if limited.limit() == 0 {
            return Err(CacheError::Integrity {
                path: path.to_string(),
                reason: format!("the NAR is larger than its signed size of {} bytes", info.nar_size),
            });
        }
        result.map_err(|e| match e.kind() {
            // A malformed NAR is bad data, not a local I/O problem. So is an
            // xz file that asks for more memory than any should need.
            std::io::ErrorKind::InvalidData | std::io::ErrorKind::OutOfMemory => {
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
    if check.is_err() {
        nar::remove_tree(&tmp)?;
    }
    check
}

/// Puts a downloaded path in place and records it as valid. Its references
/// must be valid already.
pub fn install(store: &StoreRoot, planned: &Planned, on_event: impl Fn(Event<'_>)) -> Result<(), CacheError> {
    let info = &planned.info;
    let path = &info.store_path;
    if store.is_valid(path) {
        return Ok(());
    }
    let dest = store.real_path(path);
    // Left over from an interrupted run: present on disk, never recorded.
    nar::remove_tree(&dest)?;
    std::fs::rename(download_dir(store, path), &dest)?;
    store.register(info)?;
    on_event(Event::Valid { path, nar_size: info.nar_size });
    Ok(())
}

/// Removes a download that was never installed.
pub fn discard(store: &StoreRoot, planned: &Planned) -> Result<(), CacheError> {
    Ok(nar::remove_tree(&download_dir(store, &planned.info.store_path))?)
}
