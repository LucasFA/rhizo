//! Closure queries: `rhizo closure`, `rhizo why` and `rhizo diff`.
//!
//! Path metadata comes from `--store-root` if given, then the host store,
//! then the binary cache (unless `--offline`); only narinfos are fetched.

use std::collections::BTreeMap;
use std::process::{Command, ExitCode};

use rhizo_build::BuildError;
use rhizo_build::query::{self, Sources};
use rhizo_core::StorePath;
use rhizo_core::graph::{self, Graph};
use rhizo_core::store_root::StoreRoot;

use crate::{Opts, USAGE, cache_and_keys, json_str};

pub const OPTIONS: &[&str] =
    &["--json", "--offline", "--store-root=", "--cache=", "--trusted-key=", "--sort="];

pub fn fail(e: BuildError, json: bool) -> Result<ExitCode, String> {
    if json {
        outln!(r#"{{"error":{{"code":"{}","message":{}}}}}"#, e.code(), json_str(&e.to_string()));
    } else {
        eprintln!("rhizo: {e}");
    }
    Ok(ExitCode::from(if e.code() == "build.usage" { 2 } else { 1 }))
}

pub fn human(n: u64) -> String {
    let n = n as f64;
    match n {
        n if n >= 1024.0 * 1024.0 * 1024.0 => format!("{:.1} GiB", n / (1024.0 * 1024.0 * 1024.0)),
        n if n >= 1024.0 * 1024.0 => format!("{:.1} MiB", n / (1024.0 * 1024.0)),
        n if n >= 1024.0 => format!("{:.1} KiB", n / 1024.0),
        n => format!("{n} B"),
    }
}

fn signed(n: i128) -> String {
    let s = human(n.unsigned_abs() as u64);
    if n < 0 { format!("-{s}") } else { format!("+{s}") }
}

/// Runs `body` with the sources the options name, turning errors into the
/// usual error output.
fn with_sources(
    o: &Opts,
    body: impl FnOnce(&Sources) -> Result<ExitCode, BuildError>,
) -> Result<ExitCode, String> {
    let json = o.has("--json");
    let (cache, keys) = cache_and_keys(o)?;
    let store = o.value("--store-root").map(StoreRoot::new);
    let host = Command::new("nix").arg("--version").output().is_ok_and(|o| o.status.success());
    let cache = (!o.has("--offline")).then_some((&cache, keys.as_slice()));
    let sources = Sources::new(store.as_ref(), host, cache);
    match body(&sources) {
        Ok(code) => Ok(code),
        Err(e) => fail(e, json),
    }
}

fn roots_of(installables: &[&str]) -> Result<Vec<StorePath>, BuildError> {
    let mut roots = Vec::new();
    for i in installables {
        for r in query::roots(i)? {
            if !roots.contains(&r) {
                roots.push(r);
            }
        }
    }
    Ok(roots)
}

fn warn_missing(g: &Graph, json: bool) {
    if json || g.missing().is_empty() {
        return;
    }
    eprintln!(
        "rhizo: {} paths are unknown to every source (not built anywhere yet?), so the closure is incomplete:",
        g.missing().len()
    );
    for p in g.missing() {
        eprintln!("  {p}");
    }
}

fn missing_json(g: &Graph) -> String {
    let m: Vec<String> = g.missing().iter().map(|p| json_str(&p.to_string())).collect();
    format!("[{}]", m.join(","))
}

/// `rhizo closure`: every path in the closure, with its size and the size it adds.
pub fn closure(o: &Opts) -> Result<ExitCode, String> {
    if o.args.is_empty() {
        return Err(format!("closure: expected an installable\n\n{USAGE}"));
    }
    let sort = o.value("--sort").unwrap_or("added");
    if !["added", "size", "name"].contains(&sort) {
        return Err(format!("closure: --sort must be added, size or name, not {sort:?}"));
    }
    let json = o.has("--json");
    with_sources(o, |sources| {
        let roots = roots_of(&o.args)?;
        let g = sources.graph(&roots)?;
        let added = g.added_sizes(&roots);
        let size = |p: &StorePath| g.get(p).map_or(0, |n| n.nar_size);
        let mut rows: Vec<(&StorePath, u64, u64)> = added.iter().map(|(p, a)| (p, size(p), *a)).collect();
        match sort {
            "added" => rows.sort_by(|a, b| b.2.cmp(&a.2).then(a.0.name().cmp(b.0.name()))),
            "size" => rows.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.name().cmp(b.0.name()))),
            _ => rows.sort_by(|a, b| a.0.name().cmp(b.0.name()).then(a.0.cmp(b.0))),
        }
        let total = g.closure_size(&roots);
        let source = |p: &StorePath| sources.source(p).map_or("none", |s| s.as_str());
        if json {
            for (p, s, a) in &rows {
                outln!(
                    r#"{{"path":{},"narSize":{s},"addedSize":{a},"source":"{}"}}"#,
                    json_str(&p.to_string()),
                    source(p)
                );
            }
            outln!(
                r#"{{"summary":{{"paths":{},"narSize":{total},"missing":{}}}}}"#,
                rows.len(),
                missing_json(&g)
            );
        } else {
            warn_missing(&g, json);
            outln!("{} paths, {}", rows.len(), human(total));
            outln!("{:>10}  {:>10}  path", "added", "size");
            for (p, s, a) in &rows {
                outln!("{:>10}  {:>10}  {}", human(*a), human(*s), p.base_name());
            }
        }
        Ok(ExitCode::SUCCESS)
    })
}

/// `rhizo why <installable> <target>`: a shortest reference chain from the
/// installable to each path matching `target`, and what refers to it.
pub fn why(o: &Opts) -> Result<ExitCode, String> {
    let [installable, target] = o.args[..] else {
        return Err(format!("why: expected an installable and a path or package name\n\n{USAGE}"));
    };
    let json = o.has("--json");
    with_sources(o, |sources| {
        let roots = query::roots(installable)?;
        let g = sources.graph(&roots)?;
        let closure = g.closure(&roots);
        // A store path matches itself; a name matches paths with that
        // package name, or failing that, paths whose name contains it.
        let matches: Vec<&StorePath> = if target.starts_with("/nix/store/") {
            let t = StorePath::parse(target.split('/').take(4).collect::<Vec<_>>().join("/").as_str())
                .map_err(|e| BuildError::Usage(e.to_string()))?;
            closure.iter().filter(|p| **p == t).collect()
        } else {
            let exact: Vec<&StorePath> =
                closure.iter().filter(|p| graph::parse_name(p.name()).0 == target).collect();
            if exact.is_empty() {
                closure.iter().filter(|p| p.name().contains(target)).collect()
            } else {
                exact
            }
        };
        warn_missing(&g, json);
        if matches.is_empty() {
            if json {
                outln!(r#"{{"target":{},"found":false,"missing":{}}}"#, json_str(target), missing_json(&g));
            } else {
                outln!("nothing matching {target:?} is in the closure of {installable}");
            }
            return Ok(ExitCode::from(1));
        }
        for m in matches {
            let chain = g.why(&roots, m).expect("in the closure");
            let referrers = g.referrers(&roots, m);
            if json {
                let j = |ps: &[StorePath]| {
                    ps.iter().map(|p| json_str(&p.to_string())).collect::<Vec<_>>().join(",")
                };
                outln!(
                    r#"{{"target":{},"found":true,"path":{},"chain":[{}],"referrers":[{}]}}"#,
                    json_str(target),
                    json_str(&m.to_string()),
                    j(&chain),
                    j(&referrers)
                );
            } else {
                let names: Vec<&str> = chain.iter().map(|p| p.name()).collect();
                outln!("{}", m.base_name());
                outln!("  chain: {}", names.join(" → "));
                let rs: Vec<&str> = referrers.iter().map(|p| p.name()).collect();
                match rs.len() {
                    0 => outln!("  it is a root"),
                    n => outln!("  referred to directly by {n}: {}", rs.join(", ")),
                }
            }
        }
        Ok(ExitCode::SUCCESS)
    })
}

/// `rhizo diff <before> <after>`: how two closures differ, by package name.
pub fn diff(o: &Opts) -> Result<ExitCode, String> {
    let [before, after] = o.args[..] else {
        return Err(format!("diff: expected two installables\n\n{USAGE}"));
    };
    let json = o.has("--json");
    with_sources(o, |sources| {
        let sized = |installable: &str| -> Result<(BTreeMap<StorePath, u64>, Graph), BuildError> {
            let roots = query::roots(installable)?;
            let g = sources.graph(&roots)?;
            let sizes =
                g.closure(&roots).into_iter().map(|p| (p.clone(), g.get(&p).map_or(0, |n| n.nar_size)));
            Ok((sizes.collect(), g))
        };
        let (b, gb) = sized(before)?;
        let (a, ga) = sized(after)?;
        warn_missing(&gb, json);
        warn_missing(&ga, json);
        let changes = graph::diff(&b, &a);
        let (sb, sa): (u64, u64) = (b.values().sum(), a.values().sum());
        let versions = |v: &std::collections::BTreeSet<String>| {
            v.iter().map(|s| if s.is_empty() { "∅" } else { s.as_str() }).collect::<Vec<_>>().join(", ")
        };
        if json {
            for c in &changes {
                let vs = |v: &std::collections::BTreeSet<String>| {
                    v.iter().map(|s| json_str(s)).collect::<Vec<_>>().join(",")
                };
                outln!(
                    r#"{{"name":{},"kind":"{}","before":[{}],"after":[{}],"sizeBefore":{},"sizeAfter":{}}}"#,
                    json_str(&c.name),
                    c.kind(),
                    vs(&c.before),
                    vs(&c.after),
                    c.size_before,
                    c.size_after
                );
            }
            outln!(
                r#"{{"summary":{{"before":{{"paths":{},"narSize":{sb}}},"after":{{"paths":{},"narSize":{sa}}},"missing":{}}}}}"#,
                b.len(),
                a.len(),
                missing_json(&ga)
            );
        } else {
            outln!(
                "{} paths, {} → {} paths, {} ({})",
                b.len(),
                human(sb),
                a.len(),
                human(sa),
                signed(sa as i128 - sb as i128)
            );
            let width = changes.iter().map(|c| c.name.chars().count()).max().unwrap_or(0);
            let rows: Vec<(&str, &str, String, String)> = changes
                .iter()
                .map(|c| {
                    let what = match c.kind() {
                        "added" => versions(&c.after),
                        "removed" => versions(&c.before),
                        "changed" => format!("{} → {}", versions(&c.before), versions(&c.after)),
                        _ => format!("{} (rebuilt)", versions(&c.after)),
                    };
                    (c.kind(), c.name.as_str(), what, signed(c.size_after as i128 - c.size_before as i128))
                })
                .collect();
            let what_width = rows.iter().map(|r| r.2.chars().count()).max().unwrap_or(0);
            for (kind, name, what, delta) in rows {
                outln!("{kind:<8} {name:<width$}  {what:<what_width$}  {delta:>11}");
            }
        }
        Ok(ExitCode::SUCCESS)
    })
}
