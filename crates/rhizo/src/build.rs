//! `rhizo build`: plan, then realise installables in a store root.

use std::process::ExitCode;

use rhizo_build::realise::{self, Event, Plan, Planner};
use rhizo_build::sandbox::Sandbox;
use rhizo_build::{BuildError, host};
use rhizo_core::nixbase32;
use rhizo_core::store_root::StoreRoot;

use crate::{Opts, USAGE, cache_and_keys, json_str};

pub fn run(o: &Opts) -> Result<ExitCode, String> {
    let json = o.has("--json");
    let root = o.value("--store-root").ok_or(
        "build: --store-root=DIR is required (rhizo cannot write /nix/store until it has its own daemon)",
    )?;
    if o.args.is_empty() {
        return Err(format!("build: expected an installable\n\n{USAGE}"));
    }
    let (cache, keys) = cache_and_keys(o)?;
    let store = StoreRoot::new(root);
    let fail = |e: BuildError| {
        if json {
            println!(r#"{{"error":{{"code":"{}","message":{}}}}}"#, e.code(), json_str(&e.to_string()));
        } else {
            eprintln!("rhizo: {e}");
        }
        Ok(ExitCode::from(if e.code() == "build.usage" { 2 } else { 1 }))
    };

    // Plan.
    let planned = (|| {
        let sandbox = Sandbox::detect(host::sandbox_shell()?)?;
        let targets = o.args.iter().map(|i| host::resolve(i)).collect::<Result<Vec<_>, _>>()?;
        let mut planner = Planner::new(&cache, &keys, &store, &sandbox);
        if o.has("--rebuild") {
            for t in &targets {
                planner.rebuild(t.drv_path.clone());
            }
        }
        for t in &targets {
            planner.add_target(t)?;
        }
        Ok::<_, BuildError>((planner.finish(), sandbox))
    })();
    let (plan, sandbox) = match planned {
        Ok(p) => p,
        Err(e) => return fail(e),
    };
    print_plan(&plan, &sandbox, json);
    if o.has("--dry-run") {
        return Ok(ExitCode::SUCCESS);
    }

    // Apply.
    let applied = realise::apply(&cache, &store, &sandbox, &plan, |ev| print_event(&ev, json));
    if let Err(e) = applied {
        return fail(e);
    }

    // Results, and with --rebuild, whether our build matches the cache's.
    let mut differs = false;
    for (drv, outs) in &plan.targets {
        for (name, path) in outs {
            let ours = store.info(path).map(|i| i.nar_hash);
            let compare = if o.has("--rebuild") {
                match cache.narinfo(path) {
                    Ok(Some(theirs)) => Some(Some(theirs.nar_hash) == ours),
                    _ => None,
                }
            } else {
                None
            };
            differs |= compare == Some(false);
            let hash = ours.map(|h| format!("sha256:{}", nixbase32::encode(&h))).unwrap_or_default();
            if json {
                let matches = compare.map_or("null".into(), |m| m.to_string());
                println!(
                    r#"{{"result":{{"drv":{},"output":{},"path":{},"narHash":"{hash}","matchesCache":{matches}}}}}"#,
                    json_str(&drv.to_string()),
                    json_str(name),
                    json_str(&path.to_string())
                );
            } else {
                let note = match compare {
                    Some(true) => "  (bit-identical to cache.nixos.org)",
                    Some(false) => "  (DIFFERS from the cache's build)",
                    None => "",
                };
                println!("{path}{note}");
            }
        }
    }
    Ok(if differs { ExitCode::from(1) } else { ExitCode::SUCCESS })
}

fn print_plan(plan: &Plan, sandbox: &Sandbox, json: bool) {
    let subs: Vec<_> = plan.substitutions().collect();
    let imports: Vec<_> = plan.imports().collect();
    let builds: Vec<_> = plan.builds().collect();
    let download: Option<u64> = subs.iter().map(|p| p.info.file_size).sum();
    if json {
        let list = |v: Vec<String>| v.join(",");
        let shell = sandbox.shell.as_ref().map_or("null".into(), |(p, sub)| json_str(&format!("{p}/{sub}")));
        println!(
            r#"{{"plan":{{"substitute":[{}],"import":[{}],"build":[{}],"downloadSize":{},"sandbox":{{"tool":{},"binSh":{shell}}}}}}}"#,
            list(subs.iter().map(|p| json_str(&p.info.store_path.to_string())).collect()),
            list(imports.iter().map(|i| json_str(&i.store_path.to_string())).collect()),
            list(builds.iter().map(|b| json_str(&b.drv_path.to_string())).collect()),
            download.map_or("null".into(), |n| n.to_string()),
            json_str(&sandbox.bwrap_version),
        );
        return;
    }
    let mib = |n: u64| n as f64 / (1024.0 * 1024.0);
    let dl = download.map_or("unknown size".into(), |n| format!("{:.1} MiB", mib(n)));
    println!(
        "plan: substitute {} paths ({dl}), import {} from the host store, build {} derivations",
        subs.len(),
        imports.len(),
        builds.len()
    );
    for b in &builds {
        println!("  build {}", b.drv_path);
    }
    if !builds.is_empty() {
        if let Some((p, sub)) = &sandbox.shell {
            println!("  sandbox: {}, /bin/sh = {p}/{sub}", sandbox.bwrap_version);
        }
    }
}

fn print_event(ev: &Event, json: bool) {
    let p = |s: &dyn std::fmt::Display| json_str(&s.to_string());
    match ev {
        Event::Fetching { path, .. } if json => println!(r#"{{"event":"fetching","path":{}}}"#, p(path)),
        Event::Importing { path } if json => println!(r#"{{"event":"importing","path":{}}}"#, p(path)),
        Event::Building { drv } if json => println!(r#"{{"event":"building","drv":{}}}"#, p(drv)),
        Event::Log { drv, line } if json => {
            println!(r#"{{"event":"log","drv":{},"line":{}}}"#, p(drv), json_str(line))
        }
        Event::Valid { path, nar_size } if json => {
            println!(r#"{{"event":"valid","path":{},"narSize":{nar_size}}}"#, p(path))
        }
        Event::Building { drv } => eprintln!("building {drv}"),
        Event::Log { line, .. } => eprintln!("  | {line}"),
        Event::Fetching { .. } | Event::Importing { .. } | Event::Valid { .. } => {}
    }
}
