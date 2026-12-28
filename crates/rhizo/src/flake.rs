//! `rhizo flake inputs`: the locked inputs of a flake, read from its
//! `flake.lock` without evaluating or fetching anything. And `rhizo flake
//! lock`, which writes that file.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use rhizo_build::installable;
use rhizo_core::flake_lock::{self, Input, LockFile};
use rhizo_core::flake_ref;
use rhizo_core::json::Json;
use rhizo_eval::{Change, Update, input_path};

use crate::query::fail;
use crate::{Opts, json_str};

/// What makes two locked inputs "the same source at different versions":
/// the repository, URL or path, without revision or hash.
pub(crate) fn identity(locked: &BTreeMap<String, Json>) -> Option<String> {
    let s = |k: &str| locked.get(k).and_then(Json::as_str);
    Some(match s("type")? {
        t @ ("github" | "gitlab" | "sourcehut") => format!(
            "{t}:{}{}/{}",
            s("host").map(|h| format!("{h}/")).unwrap_or_default(),
            s("owner")?.to_lowercase(),
            s("repo")?.to_lowercase()
        ),
        t @ ("git" | "tarball" | "file" | "mercurial") => format!("{t}:{}", s("url")?.split('?').next()?),
        "path" => format!("path:{}", s("path")?),
        "indirect" => format!("flake:{}", s("id")?),
        _ => return None,
    })
}

/// The lock file that the arguments name, or how to exit if it is wrong.
pub(crate) fn read(o: &Opts, command: &str) -> Result<Result<(LockFile, Vec<Input>), ExitCode>, String> {
    let json = o.has("--json");
    let arg = match o.args[..] {
        [] => ".",
        [a] => a,
        _ => return Err(format!("flake {command}: expected at most one flake directory or flake.lock")),
    };
    let file: PathBuf =
        if Path::new(arg).is_dir() { Path::new(arg).join("flake.lock") } else { PathBuf::from(arg) };
    let text = std::fs::read_to_string(&file).map_err(|e| format!("{}: {e}", file.display()))?;
    match LockFile::parse(&text).and_then(|l| l.inputs().map(|i| (l, i))) {
        Ok(found) => Ok(Ok(found)),
        Err(e) => {
            if json {
                outln!(r#"{{"error":{{"code":"{}","message":{}}}}}"#, e.code(), json_str(&e.to_string()));
            } else {
                eprintln!("rhizo: {}: {e}", file.display());
            }
            Ok(Err(ExitCode::from(2)))
        }
    }
}

/// Without the NAR hash, which makes lines unreadable. `--json` has it.
pub(crate) fn short(url: &str) -> String {
    let (base, q) = url.split_once('?').unwrap_or((url, ""));
    let q: Vec<&str> = q.split('&').filter(|kv| !kv.is_empty() && !kv.starts_with("narHash=")).collect();
    if q.is_empty() { base.to_owned() } else { format!("{base}?{}", q.join("&")) }
}

pub fn inputs(o: &Opts) -> Result<ExitCode, String> {
    let json = o.has("--json");
    let (lock, inputs) = match read(o, "inputs")? {
        Ok(found) => found,
        Err(code) => return Ok(code),
    };

    let width = inputs.iter().map(|i| i.path.join("/").chars().count()).max().unwrap_or(0);
    for i in &inputs {
        let name = i.path.join("/");
        let node = i.node.as_deref().map(|n| &lock.nodes[n]);
        let locked = node.and_then(|n| n.locked.as_ref());
        let url = locked.and_then(flake_ref::to_url);
        let store = locked.and_then(flake_lock::store_path);
        let modified = locked.and_then(|l| l.get("lastModified")).and_then(Json::as_u64);
        if json {
            let opt = |v: Option<String>| v.map_or("null".into(), |s| json_str(&s));
            let follows = i
                .follows
                .as_ref()
                .map(|f| format!("[{}]", f.iter().map(|e| json_str(e)).collect::<Vec<_>>().join(",")));
            outln!(
                r#"{{"input":{},"follows":{},"node":{},"flake":{},"url":{},"storePath":{},"lastModified":{},"locked":{}}}"#,
                json_str(&name),
                follows.unwrap_or("null".into()),
                opt(i.node.clone()),
                node.is_none_or(|n| n.flake),
                opt(url),
                opt(store.map(|p| p.to_string())),
                modified.map_or("null".into(), |m| m.to_string()),
                locked.map_or("null".into(), |l| Json::Object(l.clone()).dump())
            );
            continue;
        }
        let what = match (&i.follows, &i.node) {
            (Some(f), Some(n)) if lock.nodes[n].locked.is_none() => {
                format!("follows {:?} (the root flake)", f.join("/"))
            }
            (Some(f), Some(_)) => format!("follows {}", f.join("/")),
            (Some(f), None) => format!("follows {} (which does not exist)", f.join("/")),
            (None, _) => {
                let mut s = url
                    .map(|url| short(&url))
                    .unwrap_or_else(|| locked.map_or("?".into(), |l| Json::Object(l.clone()).dump()));
                if let Some(m) = modified {
                    s.push_str(&format!(" ({})", flake_lock::date(m)));
                }
                if node.is_some_and(|n| !n.flake) {
                    s.push_str(" [not a flake]");
                }
                s
            }
        };
        outln!("{name:<width$}  {what}");
    }

    // The same source locked at more than one version.
    let mut versions: BTreeMap<String, BTreeSet<(String, String)>> = BTreeMap::new();
    for i in inputs.iter().filter(|i| i.follows.is_none()) {
        let Some(locked) = i.node.as_ref().and_then(|n| lock.nodes[n].locked.as_ref()) else { continue };
        let Some(id) = identity(locked) else { continue };
        let version =
            locked.get("rev").or(locked.get("narHash")).and_then(Json::as_str).unwrap_or("?").to_owned();
        versions.entry(id).or_default().insert((version, i.path.join("/")));
    }
    let mut dups = Vec::new();
    for (id, vs) in &versions {
        let distinct: BTreeSet<&String> = vs.iter().map(|(v, _)| v).collect();
        if distinct.len() > 1 {
            dups.push((id, distinct.len(), vs.iter().map(|(_, p)| p.as_str()).collect::<Vec<_>>()));
        }
    }
    if json {
        let d: Vec<String> = dups
            .iter()
            .map(|(id, n, ps)| {
                let ps: Vec<String> = ps.iter().map(|p| json_str(p)).collect();
                format!(r#"{{"source":{},"versions":{n},"inputs":[{}]}}"#, json_str(id), ps.join(","))
            })
            .collect();
        outln!(
            r#"{{"summary":{{"inputs":{},"lockVersion":{},"duplicates":[{}]}}}}"#,
            inputs.len(),
            lock.version,
            d.join(",")
        );
    } else {
        for (id, n, ps) in &dups {
            outln!("note: {id} is locked at {n} versions, by {}", ps.join(", "));
        }
    }
    Ok(ExitCode::SUCCESS)
}

pub fn lock(o: &Opts) -> Result<ExitCode, String> {
    let json = o.has("--json");
    let reference = match o.args[..] {
        [] => ".",
        [flake] => flake,
        _ => return Err("flake lock: expected at most one flake; `--update=INPUT` names an input".into()),
    };
    let update = Update {
        all: o.has("--update-all"),
        inputs: o.values("--update").into_iter().map(input_path).collect(),
    };
    let check = o.has("--check");
    let locking = match installable::write_lock(reference, &update, check) {
        Ok(locking) => locking,
        Err(e) => return fail(e, json),
    };
    for warning in &locking.warnings {
        eprintln!("rhizo: warning: {warning}");
    }
    let file = locking.file.display().to_string();
    for change in &locking.changes {
        let Change { input, before, after } = change;
        if json {
            let text = |s: &Option<String>| s.as_deref().map_or("null".into(), json_str);
            let (before, after) = (text(before), text(after));
            outln!(r#"{{"input":{},"before":{before},"after":{after}}}"#, json_str(input));
            continue;
        }
        match (before, after) {
            (None, Some(is)) => outln!("add     {input}: {is}"),
            (Some(was), None) => outln!("remove  {input}: {was}"),
            (Some(was), Some(is)) => outln!("update  {input}: {was} -> {is}"),
            (None, None) => {}
        }
    }
    if json {
        outln!(
            r#"{{"lockFile":{},"changed":{},"written":{}}}"#,
            json_str(&file),
            locking.changed,
            locking.changed && !check
        );
    } else if !locking.changed {
        outln!("{file} is up to date");
    } else if check {
        outln!("{file} is not up to date");
    } else {
        outln!("wrote {file}");
    }
    Ok(ExitCode::from(u8::from(check && locking.changed)))
}
