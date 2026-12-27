//! `exportReferencesGraph`: telling a builder the closures of some of its
//! inputs, with which it can make disk images or registration databases.
//!
//! Without structured attributes the variable is a list of file name and
//! store path pairs, and each file lists a closure in the format that
//! `nix-store --load-db` reads. With structured attributes it is an object,
//! and each of its keys becomes an attribute holding a list of path infos.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Component, Path};

use rhizo_core::json::Json;
use rhizo_core::narinfo::NarInfo;
use rhizo_core::store_root::StoreRoot;
use rhizo_core::{StorePath, nixbase32};

/// The infos of the closure of `paths`, which must be inputs of the build.
fn closure(
    paths: &[&str],
    inputs: &BTreeSet<StorePath>,
    store: &StoreRoot,
) -> Result<BTreeMap<StorePath, NarInfo>, String> {
    let mut roots = Vec::new();
    for p in paths {
        // A path inside a store path stands for the store path.
        let top: String = p.split('/').take(4).collect::<Vec<_>>().join("/");
        let root = StorePath::parse(&top).map_err(|e| format!("exportReferencesGraph: {e}"))?;
        if !inputs.contains(&root) {
            return Err(format!("exportReferencesGraph: {root} is not an input of the build"));
        }
        roots.push(root);
    }
    let closure = store.closure(&roots).map_err(|e| e.to_string())?;
    if let Some(drv) = closure.iter().find(|p| p.drv_name().is_some()) {
        // Nix would add the outputs of every derivation in there.
        return Err(format!("exportReferencesGraph of a derivation ({drv})"));
    }
    closure
        .into_iter()
        .map(|p| store.info(&p).map(|i| (p.clone(), i)).ok_or_else(|| format!("{p} is not valid")))
        .collect()
}

/// The files to put in the build directory: names and contents.
pub fn files(
    spec: &str,
    inputs: &BTreeSet<StorePath>,
    store: &StoreRoot,
) -> Result<Vec<(String, String)>, String> {
    let words: Vec<&str> = spec.split_whitespace().collect();
    if !words.len().is_multiple_of(2) {
        return Err("exportReferencesGraph: expected pairs of a file name and a store path".into());
    }
    let mut files = Vec::new();
    for pair in words.chunks_exact(2) {
        let mut parts = Path::new(pair[0]).components();
        if !matches!((parts.next(), parts.next()), (Some(Component::Normal(_)), None)) {
            return Err(format!("exportReferencesGraph: {:?} is not a file name", pair[0]));
        }
        let mut text = String::new();
        for (path, info) in closure(&pair[1..], inputs, store)? {
            // The empty line is the deriver, which Nix leaves out here.
            let _ = writeln!(text, "{path}\n\n{}", info.references.len());
            info.references.iter().for_each(|r| text.push_str(&format!("{r}\n")));
        }
        files.push((pair[0].to_owned(), text));
    }
    Ok(files)
}

/// The attributes to add to `.attrs.json`.
pub fn attrs(
    spec: &Json,
    inputs: &BTreeSet<StorePath>,
    store: &StoreRoot,
) -> Result<BTreeMap<String, Json>, String> {
    fn strings<'a>(v: &'a Json, out: &mut Vec<&'a str>) -> Result<(), String> {
        match v {
            Json::String(s) => out.push(s),
            Json::Array(v) => v.iter().try_for_each(|v| strings(v, out))?,
            _ => return Err("exportReferencesGraph: expected store paths".into()),
        }
        Ok(())
    }
    let string = |s: String| Json::String(s);
    let number = |n: u64| Json::Number(n.to_string());
    let spec = spec.as_object().ok_or("exportReferencesGraph is not an object")?;
    let mut attrs = BTreeMap::new();
    for (name, paths) in spec {
        let mut roots = Vec::new();
        strings(paths, &mut roots)?;
        let infos = closure(&roots, inputs, store)?;
        let mut list = Vec::new();
        for (path, info) in &infos {
            let closure = store.closure([path]).map_err(|e| e.to_string())?;
            let references = info.references.iter().map(|r| string(r.to_string())).collect();
            let mut entry = BTreeMap::from([
                ("closureSize".to_owned(), number(closure.iter().map(|p| infos[p].nar_size).sum())),
                ("narHash".to_owned(), string(format!("sha256:{}", nixbase32::encode(&info.nar_hash)))),
                ("narSize".to_owned(), number(info.nar_size)),
                ("path".to_owned(), string(path.to_string())),
                ("references".to_owned(), Json::Array(references)),
                ("valid".to_owned(), Json::Bool(true)),
            ]);
            if let Some(ca) = &info.ca {
                entry.insert("ca".to_owned(), string(ca.clone()));
            }
            list.push(Json::Object(entry));
        }
        attrs.insert(name.clone(), Json::Array(list));
    }
    Ok(attrs)
}
