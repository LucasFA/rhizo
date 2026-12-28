//! `rhizo flake follows`: which inputs aren't what the flakes that have them
//! were locked with. With `follows`, a flake gets versions of its inputs that
//! nobody may have tried it with.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::ExitCode;

use rhizo_build::{BuildError, source};
use rhizo_core::flake_lock::{self, LockFile};
use rhizo_core::flake_ref::{self, Attrs};
use rhizo_core::json::Json;

use crate::flake::{identity, read, short};
use crate::query::fail;
use crate::{Opts, json_str};

/// The lock file in the source of a flake, if it has one.
fn own_lock(locked: &Attrs, sources: &Path) -> Result<Option<LockFile>, BuildError> {
    let text = |key: &str| locked.get(key).and_then(Json::as_str);
    if text("type") == Some("path") && !text("path").unwrap_or_default().starts_with('/') {
        return Ok(None); // It is in another one, which has the lock file.
    }
    let file = source::fetch(locked, sources)?.join(text("dir").unwrap_or_default()).join("flake.lock");
    match std::fs::read_to_string(&file) {
        Ok(text) => LockFile::parse(&text).map(Some).map_err(|e| BuildError::Host(e.to_string())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn is_same(a: &Attrs, b: &Attrs) -> bool {
    a.get("narHash") == b.get("narHash") && a.get("dir") == b.get("dir")
}

pub fn follows(o: &Opts) -> Result<ExitCode, String> {
    let json = o.has("--json");
    let (lock, inputs) = match read(o, "follows")? {
        Ok(found) => found,
        Err(code) => return Ok(code),
    };
    let sources = match source::directory() {
        Ok(dir) => dir,
        Err(e) => return fail(e, json),
    };
    let at = |lock: &LockFile, path: &[String]| -> Option<Attrs> {
        lock.nodes[lock.resolve(path).ok()??].locked.clone()
    };
    let mut own_locks: BTreeMap<&[String], Option<LockFile>> = BTreeMap::new();
    let mut replaced = 0;
    for input in &inputs {
        let (path, Some(is)) = (&input.path, at(&lock, &input.path)) else { continue };
        let (_, parent) = path.split_last().expect("it has a name");
        // The outermost flake that has the same parent knows best: what it does
        // to the inputs of its inputs is a choice of those who made it.
        let mut was = None;
        for n in 1..path.len() {
            if !own_locks.contains_key(&path[..n]) {
                let Some(locked) = at(&lock, &path[..n]) else { continue };
                match own_lock(&locked, &sources) {
                    Ok(own) => own_locks.insert(&path[..n], own),
                    Err(e) => return fail(e, json),
                };
            }
            let Some(own) = &own_locks[&path[..n]] else { continue };
            let is_parent = n == parent.len()
                || at(own, &parent[n..]).zip(at(&lock, parent)).is_some_and(|(a, b)| is_same(&a, &b));
            if is_parent && let Some(locked) = at(own, &path[n..]) {
                was = Some((path[..n].join("/"), locked));
                break;
            }
        }
        let Some((by, was)) = was.filter(|(_, was)| !is_same(was, &is)) else { continue };
        replaced += 1;

        let time = |attrs: &Attrs| attrs.get("lastModified").and_then(Json::as_u64);
        let (now, then) = (time(&is), time(&was));
        let change = match (identity(&is) == identity(&was), now.zip(then)) {
            (false, _) => "other-source",
            (true, Some((now, then))) if now > then => "newer",
            (true, Some((now, then))) if now < then => "older",
            _ => "other-version",
        };
        let url =
            |attrs: &Attrs| flake_ref::to_url(attrs).unwrap_or_else(|| Json::Object(attrs.clone()).dump());
        if json {
            let number = |n: Option<u64>| n.map_or("null".into(), |n| n.to_string());
            let follows =
                input.follows.as_ref().map(|f| f.iter().map(|part| json_str(part)).collect::<Vec<_>>());
            outln!(
                r#"{{"input":{},"follows":{},"change":"{change}","url":{},"lastModified":{},"lockedBy":{},"was":{{"url":{},"lastModified":{}}}}}"#,
                json_str(&path.join("/")),
                follows.map_or("null".into(), |f| format!("[{}]", f.join(","))),
                json_str(&url(&is)),
                number(now),
                json_str(&by),
                json_str(&url(&was)),
                number(then)
            );
            continue;
        }
        let show = |attrs: &Attrs, time: Option<u64>| match time {
            Some(time) => format!("{} ({})", short(&url(attrs)), flake_lock::date(time)),
            None => short(&url(attrs)),
        };
        let days = now.zip(then).map(|(now, then)| now.abs_diff(then) / 86_400);
        let what = match (change, days) {
            ("other-source", _) => "another source".to_owned(),
            ("newer" | "older", Some(0)) => format!("{change}, by less than a day"),
            ("newer" | "older", Some(1)) => format!("1 day {change}"),
            ("newer" | "older", Some(days)) => format!("{days} days {change}"),
            _ => "another version".to_owned(),
        };
        let follows = input.follows.as_ref().map(|f| format!(", follows {}", f.join("/")));
        outln!("{}: {what}{}", path.join("/"), follows.unwrap_or_default());
        outln!("  is   {}", show(&is, now));
        outln!("  was  {} in the lock file of {by}", show(&was, then));
    }
    if json {
        outln!(r#"{{"summary":{{"inputs":{},"replaced":{replaced}}}}}"#, inputs.len());
    } else if replaced == 0 {
        outln!("all inputs are what the flakes that have them were locked with");
    }
    Ok(ExitCode::SUCCESS)
}
