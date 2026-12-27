//! `rhizo index` and `rhizo lookup`: the output-path index of a flake.

use std::process::ExitCode;

use rhizo_build::BuildError;
use rhizo_build::host;
use rhizo_build::index::{self, Entry, Event, Index};
use rhizo_core::StorePath;

use crate::query::fail;
use crate::{Opts, USAGE, json_str};

fn system(o: &Opts) -> Result<String, BuildError> {
    o.value("--system").map_or_else(host::system, |s| Ok(s.to_owned()))
}

/// `rhizo index [<flake>]`: builds the index unless it is already there.
pub fn build(o: &Opts) -> Result<ExitCode, String> {
    let json = o.has("--json");
    let flake_ref = match o.args[..] {
        [] => "nixpkgs",
        [f] => f,
        _ => return Err(format!("index: expected at most one flake reference\n\n{USAGE}")),
    };
    let jobs = match o.value("--jobs") {
        None => index::default_jobs(),
        Some(n) => n
            .parse()
            .ok()
            .filter(|n| *n > 0)
            .ok_or_else(|| format!("index: --jobs must be a positive number, not {n:?}"))?,
    };
    let result = (|| {
        let flake = host::lock_flake(flake_ref)?;
        let system = system(o)?;
        let file = index::file(&index::directory()?, &flake, &system);
        let cached = if o.has("--refresh") { None } else { Index::load(&file)? };
        let built = cached.is_none();
        let index = match cached {
            Some(i) => i,
            None => {
                let i = Index::build(&flake, &system, jobs, |ev| match ev {
                    Event::Listed { attrs } if json => outln!(r#"{{"event":"listed","attrs":{attrs}}}"#),
                    Event::Evaluated { done, attrs } if json => {
                        outln!(r#"{{"event":"evaluated","done":{done},"attrs":{attrs}}}"#)
                    }
                    Event::Listed { attrs } => {
                        eprintln!("{attrs} packages to evaluate, {jobs} processes at a time")
                    }
                    Event::Evaluated { done, attrs } => eprintln!("  {done}/{attrs}"),
                })?;
                i.save(&file)?;
                i
            }
        };
        let (c, file) = (index.counts(), file.display().to_string());
        if json {
            outln!(
                r#"{{"index":{{"url":{},"rev":{},"system":{},"file":{},"built":{built},"packages":{},"refused":{},"failed":{}}}}}"#,
                json_str(&index.url),
                index.rev.as_deref().map_or("null".into(), json_str),
                json_str(&index.system),
                json_str(&file),
                c.packages,
                c.refused,
                c.failed
            );
        } else {
            outln!("{}", index.url);
            outln!(
                "{}: {} packages, {} refused (unfree, broken, …), {} failed to evaluate",
                index.system,
                c.packages,
                c.refused,
                c.failed
            );
            outln!("{file}{}", if built { "" } else { "  (already built)" });
        }
        Ok(ExitCode::SUCCESS)
    })();
    result.or_else(|e| fail(e, json))
}

/// `rhizo lookup <flake> <attr|store path>...`: attributes to store paths and
/// back, from the index alone.
pub fn lookup(o: &Opts) -> Result<ExitCode, String> {
    let json = o.has("--json");
    let [flake_ref, ref queries @ ..] = o.args[..] else {
        return Err(format!("lookup: expected a flake reference\n\n{USAGE}"));
    };
    if queries.is_empty() {
        return Err(format!("lookup: expected an attribute or a store path\n\n{USAGE}"));
    }
    let result = (|| {
        let (flake, system) = (host::lock_flake(flake_ref)?, system(o)?);
        let index = Index::load(&index::file(&index::directory()?, &flake, &system))?
            .ok_or_else(|| BuildError::NoIndex(format!("{} on {system}", flake.url)))?;
        let mut all = true;
        for q in queries {
            all &= if q.starts_with('/') { providers(&index, q, json)? } else { outputs(&index, q, json)? };
        }
        Ok(ExitCode::from(if all { 0 } else { 1 }))
    })();
    result.or_else(|e| fail(e, json))
}

fn outputs(index: &Index, query: &str, json: bool) -> Result<bool, BuildError> {
    let attr = index::parse_attr(query)
        .ok_or_else(|| BuildError::Usage(format!("{query:?} is not an attribute path")))?;
    let entry = index.get(&attr);
    let q = json_str(query);
    match &entry {
        Some(Entry::Package { install, outputs }) if json => {
            let install: Vec<String> = install.iter().map(|o| json_str(o)).collect();
            let outputs: Vec<String> = outputs
                .iter()
                .map(|(o, p)| format!("{}:{}", json_str(o), json_str(&p.to_string())))
                .collect();
            outln!(
                r#"{{"attr":{q},"status":"ok","install":[{}],"outputs":{{{}}}}}"#,
                install.join(","),
                outputs.join(",")
            );
        }
        Some(Entry::Package { install, outputs }) => {
            for (o, p) in outputs {
                outln!(
                    "{query}^{o}  {p}{}",
                    if install.contains(o) { "" } else { "  (not installed by default)" }
                );
            }
        }
        Some(Entry::Refused) if json => outln!(r#"{{"attr":{q},"status":"refused"}}"#),
        Some(Entry::Refused) => outln!("{query}  refused by the flake (unfree, broken, insecure, …)"),
        Some(Entry::Failed(why)) if json => {
            outln!(r#"{{"attr":{q},"status":"failed","message":{}}}"#, json_str(why))
        }
        Some(Entry::Failed(why)) => outln!("{query}  fails to evaluate: {why}"),
        None if json => outln!(r#"{{"attr":{q},"status":"unknown"}}"#),
        None => outln!("{query}  not in the index"),
    }
    Ok(matches!(entry, Some(Entry::Package { .. })))
}

fn providers(index: &Index, query: &str, json: bool) -> Result<bool, BuildError> {
    let path = StorePath::parse(query).map_err(|e| BuildError::Usage(e.to_string()))?;
    let found = index.providers(&path);
    if json {
        let attrs: Vec<String> = found
            .iter()
            .map(|(a, o)| format!(r#"{{"attr":{},"output":{}}}"#, json_str(a), json_str(o)))
            .collect();
        outln!(r#"{{"path":{},"attrs":[{}]}}"#, json_str(query), attrs.join(","));
    } else if found.is_empty() {
        outln!("{query}  is no package's output in the index");
    } else {
        found.iter().for_each(|(a, o)| outln!("{query}  {a}^{o}"));
    }
    Ok(!found.is_empty())
}
