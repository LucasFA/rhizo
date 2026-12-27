//! Derivations from JSON, in the format (version 4) of `nix derivation show`
//! and `nix derivation add`: how a program that isn't the Nix evaluator
//! writes a derivation.
//!
//! Unlike Nix, unknown keys are errors: a misspelt one would otherwise
//! silently give another derivation.

use std::collections::{BTreeMap, BTreeSet};

use crate::derivation::{Derivation, DrvError, DrvHasher, Output};
use crate::json::Json;
use crate::store_path::StorePath;
use crate::{base64, hash};

fn err<T>(why: impl Into<String>) -> Result<T, DrvError> {
    Err(DrvError::Json(why.into()))
}

/// The entries of the object `v`, all of which must be in `known`.
fn object<'a>(v: &'a Json, what: &str, known: &[&str]) -> Result<&'a BTreeMap<String, Json>, DrvError> {
    let Some(m) = v.as_object() else { return err(format!("{what} must be an object")) };
    match m.keys().find(|k| !known.is_empty() && !known.contains(&k.as_str())) {
        Some(k) => err(format!("{what} has an unknown key {k:?}; known are {}", known.join(", "))),
        None => Ok(m),
    }
}

fn string(v: Option<&Json>, what: &str) -> Result<String, DrvError> {
    v.and_then(Json::as_str).map(str::to_owned).map_or_else(|| err(format!("{what} must be a string")), Ok)
}

fn strings<C: FromIterator<String>>(v: Option<&Json>, what: &str) -> Result<C, DrvError> {
    let Some(v) = v.and_then(Json::as_array) else { return err(format!("{what} must be a list of strings")) };
    v.iter().map(|x| string(Some(x), &format!("each of {what}"))).collect()
}

fn store_path(base: &str) -> Result<String, DrvError> {
    Ok(StorePath::from_base_name(base)?.to_string())
}

/// Checks that Nix prints the numbers in `v` as they are written, because
/// `__json` has them the way Nix prints them.
fn check_numbers(v: &Json) -> Result<(), DrvError> {
    match v {
        Json::Array(xs) => xs.iter().try_for_each(check_numbers),
        Json::Object(m) => m.values().try_for_each(check_numbers),
        Json::Number(n) => {
            let integer = n.parse::<i64>().is_ok_and(|i| i.to_string() == *n);
            // Outside of this range, notations differ.
            let float = n.parse::<f64>().is_ok_and(|f| {
                (f == 0.0 || (1e-4..1e15).contains(&f.abs())) && n.contains('.') && format!("{f:?}") == *n
            });
            if integer || float { Ok(()) } else { err(format!("write the number {n} in its shortest form")) }
        }
        _ => Ok(()),
    }
}

fn output(name: &str, v: &Json) -> Result<Output, DrvError> {
    let what = format!("output {name:?}");
    let m = object(v, &what, &["path", "hash", "method", "hashAlgo", "impure"])?;
    if m.contains_key("hashAlgo") || m.contains_key("impure") {
        return Err(DrvError::Unsupported(format!("floating or impure {what}")));
    }
    let path = match m.get("path") {
        None | Some(Json::Null) => String::new(),
        p => store_path(&string(p, &format!("the path of {what}"))?)?,
    };
    if !m.contains_key("hash") && !m.contains_key("method") {
        return Ok(Output { path, ..Output::default() });
    }
    let sri = string(m.get("hash"), &format!("the hash of {what}"))?;
    let prefix = match string(m.get("method"), &format!("the method of {what}"))?.as_str() {
        "flat" => "",
        "nar" => "r:",
        "text" => "text:",
        other => return Err(DrvError::Unsupported(format!("ingestion method {other:?}"))),
    };
    let sizes = [("md5", 16), ("sha1", 20), ("sha256", 32), ("sha512", 64)];
    let parsed = sri.split_once('-').and_then(|(algo, b64)| {
        let raw = base64::decode(b64).filter(|raw| sizes.contains(&(algo, raw.len())))?;
        Some((format!("{prefix}{algo}"), hash::hex(&raw)))
    });
    let Some((hash_algo, hash)) = parsed else {
        return err(format!("the hash of {what} must look like sha256-<base64>, not {sri:?}"));
    };
    Ok(Output { path, hash_algo, hash })
}

/// Reads a derivation and its name. Output paths can be missing, to be
/// filled in by [`complete`].
pub fn parse(v: &Json) -> Result<(String, Derivation), DrvError> {
    let keys =
        ["name", "version", "outputs", "inputs", "system", "builder", "args", "env", "structuredAttrs"];
    let m = object(v, "the derivation", &keys)?;
    if m.get("version").and_then(Json::as_u64) != Some(4) {
        return err("version must be 4");
    }
    let mut drv = Derivation {
        platform: string(m.get("system"), "system")?,
        builder: string(m.get("builder"), "builder")?,
        args: strings(m.get("args"), "args")?,
        ..Derivation::default()
    };
    for (k, v) in object(m.get("env").unwrap_or(&Json::Null), "env", &[])? {
        drv.env.insert(k.clone(), string(Some(v), &format!("env.{k}"))?);
    }
    if let Some(attrs) = m.get("structuredAttrs").filter(|a| **a != Json::Null) {
        object(attrs, "structuredAttrs", &[])?;
        check_numbers(attrs)?;
        if drv.env.insert("__json".into(), attrs.dump()).is_some() {
            return err("env has __json, which is where structuredAttrs go");
        }
    }
    for (name, v) in object(m.get("outputs").unwrap_or(&Json::Null), "outputs", &[])? {
        drv.outputs.insert(name.clone(), output(name, v)?);
    }
    if drv.outputs.is_empty() {
        return err("outputs must not be empty");
    }
    let inputs = object(m.get("inputs").unwrap_or(&Json::Null), "inputs", &["drvs", "srcs"])?;
    for src in strings::<Vec<_>>(inputs.get("srcs"), "inputs.srcs")? {
        drv.input_srcs.insert(store_path(&src)?);
    }
    for (path, v) in object(inputs.get("drvs").unwrap_or(&Json::Null), "inputs.drvs", &[])? {
        let input = object(v, path, &["outputs", "dynamicOutputs"])?;
        if input.get("dynamicOutputs").and_then(Json::as_object).is_some_and(|d| !d.is_empty()) {
            return Err(DrvError::Unsupported(format!("dynamic outputs of {path}")));
        }
        if !path.ends_with(".drv") {
            return err(format!("{path} in inputs.drvs is not a derivation"));
        }
        let outputs: BTreeSet<String> = strings(input.get("outputs"), &format!("the outputs of {path}"))?;
        drv.input_drvs.insert(store_path(path)?, outputs);
    }
    Ok((string(m.get("name"), "name")?, drv))
}

/// Computes the output paths of `drv`, writes them where they are missing
/// or empty, in the outputs and the environment, and returns the path of the
/// `.drv` file. A path that is there already must be the right one.
pub fn complete<L>(name: &str, drv: &mut Derivation, hasher: &mut DrvHasher<L>) -> Result<StorePath, DrvError>
where
    L: FnMut(&str) -> Result<Derivation, DrvError>,
{
    let fixed = drv.fixed_output()?.is_some();
    if !fixed && drv.outputs.values().any(|o| !o.hash.is_empty()) {
        return Err(DrvError::Unsupported("a fixed output that is not the only one".into()));
    }
    let mut blank = drv.clone();
    // Paths are not part of the hash, but the hasher takes an empty one for
    // a floating output.
    blank.outputs.values_mut().for_each(|o| o.path = "/".into());
    for (out, path) in hasher.output_paths(&blank, name)? {
        let path = path.to_string();
        let recorded = &mut drv.outputs.get_mut(&out).expect("the same outputs").path;
        let variable = match drv.env.get_mut(&out) {
            Some(v) => v,
            None if fixed => drv.env.entry(out.clone()).or_default(),
            // It is part of what is hashed, so it cannot be added silently.
            None => {
                return err(format!("env has no {out:?}; it must have every output, with an empty value"));
            }
        };
        for (at, place) in [("outputs", recorded), ("env", variable)] {
            if place.is_empty() {
                place.clone_from(&path);
            } else if *place != path {
                return err(format!(
                    "{at}.{out} is {place}, but should be {path}, or empty to have it computed"
                ));
            }
        }
    }
    drv.drv_path(name)
}
