//! Adding derivations to a store root, for whoever writes them without Nix.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Cursor;

use rhizo_core::derivation::DrvHasher;
use rhizo_core::json::Json;
use rhizo_core::narinfo::NarInfo;
use rhizo_core::nixbase32;
use rhizo_core::store_root::StoreRoot;
use rhizo_core::{StorePath, drv_json, hash, nar};

use crate::realise::load_drv;
use crate::{BuildError, host};

/// The path of a derivation, and its outputs.
#[derive(Debug)]
pub struct Added {
    pub drv_path: StorePath,
    pub outputs: BTreeMap<String, String>,
}

/// Writes the derivation that `json` describes (see [`drv_json`]) to `store`,
/// along with what it refers to, which can be in the host store until now.
/// With `dry_run`, only computes its paths.
pub fn add(store: &StoreRoot, json: &Json, dry_run: bool) -> Result<Added, BuildError> {
    let (name, mut drv) = drv_json::parse(json)?;
    let mut hasher = DrvHasher::new(|p: &str| load_drv(store, p));
    let drv_path = drv_json::complete(&name, &mut drv, &mut hasher)?;
    let outputs = drv.outputs.iter().map(|(name, o)| (name.clone(), o.path.clone())).collect();
    let added = Added { drv_path, outputs };
    if dry_run || store.is_valid(&added.drv_path) {
        return Ok(added);
    }

    store.prepare()?;
    let mut references = drv.references()?;
    references.sort();
    import(store, &references)?;
    let text = drv.to_aterm().into_bytes();
    // `restore` writes files the way they must be in a store.
    let dest = store.real_path(&added.drv_path);
    nar::remove_tree(&dest)?;
    let (nar_hash, nar_size) = nar::restore(Cursor::new(nar::of_file(&text)), &dest)?;
    store.register(&NarInfo {
        store_path: added.drv_path.clone(),
        url: String::new(),
        compression: "none".into(),
        file_hash: None,
        file_size: None,
        nar_hash,
        nar_size,
        references,
        deriver: None,
        sigs: Vec::new(),
        ca: Some(format!("text:sha256:{}", nixbase32::encode(&hash::sha256(&text)))),
    })?;
    Ok(added)
}

/// Copies the closures of `paths` from the host store, except what `store`
/// has already.
fn import(store: &StoreRoot, paths: &[StorePath]) -> Result<(), BuildError> {
    let mut infos: BTreeMap<StorePath, NarInfo> = BTreeMap::new();
    let mut next: BTreeSet<StorePath> = paths.iter().filter(|p| !store.is_valid(p)).cloned().collect();
    while !next.is_empty() {
        // Asking Nix takes a while each time, and a derivation says itself
        // what it refers to. So all derivations are in the first question.
        let mut todo: Vec<StorePath> = next.iter().cloned().collect();
        while let Some(p) = todo.pop() {
            if p.drv_name().is_none() {
                continue;
            }
            for r in load_drv(store, &p.to_string())?.references()? {
                if !store.is_valid(&r) && !infos.contains_key(&r) && next.insert(r.clone()) {
                    todo.push(r);
                }
            }
        }
        let asked: Vec<StorePath> = std::mem::take(&mut next).into_iter().collect();
        for (path, info) in asked.iter().zip(host::path_infos(&asked)?) {
            let info = info.ok_or_else(|| {
                BuildError::Usage(format!("{path} is neither in the store root nor in the host store"))
            })?;
            infos.insert(path.clone(), info);
        }
        let references = infos.values().flat_map(|i| &i.references);
        next = references.filter(|r| !infos.contains_key(*r) && !store.is_valid(r)).cloned().collect();
    }
    // Each path after those it refers to.
    while !infos.is_empty() {
        let is_ready =
            |i: &NarInfo| i.references.iter().all(|r| *r == i.store_path || !infos.contains_key(r));
        let ready: Vec<StorePath> =
            infos.values().filter(|i| is_ready(i)).map(|i| i.store_path.clone()).collect();
        if ready.is_empty() {
            return Err(BuildError::Host("the host store has a cycle of references".into()));
        }
        for path in ready {
            let info = infos.remove(&path).expect("listed above");
            let dest = store.real_path(&path);
            nar::remove_tree(&dest)?;
            fs::create_dir_all(store.store_dir())?;
            host::copy_path(&info, &dest)?;
            store.register(&info)?;
        }
    }
    Ok(())
}
