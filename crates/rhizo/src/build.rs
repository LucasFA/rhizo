//! `rhizo build`: plan, then realise installables in a store root.

use std::process::ExitCode;

use rhizo_build::add;
use rhizo_build::installable::Instances;
use rhizo_build::realise::{self, Event, Plan, Planner};
use rhizo_build::sandbox::Sandbox;
use rhizo_build::{BuildError, host, import, installable};
use rhizo_core::narinfo::NarInfo;
use rhizo_core::nixbase32;
use rhizo_core::store_root::StoreRoot;

use crate::{Opts, USAGE, cache_and_keys, json_str, plan};

pub fn run(o: &Opts) -> Result<ExitCode, String> {
    let json = o.has("--json");
    let root = o.value("--store-root").ok_or(
        "build: --store-root=DIR is required (rhizo cannot write /nix/store until it has its own daemon)",
    )?;
    if o.args.is_empty() {
        return Err(format!("build: expected an installable\n\n{USAGE}"));
    }
    let plan = match realise(o, root, &o.args, &[], |_, _| {})? {
        Ok((plan, _)) => plan,
        Err(code) => return Ok(code),
    };
    let store = StoreRoot::new(root);
    let (cache, _) = cache_and_keys(o)?;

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
                outln!(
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
                outln!("{path}{note}");
            }
        }
    }
    Ok(if differs { ExitCode::from(1) } else { ExitCode::SUCCESS })
}

/// Prints the plan for the installables, and does it. `more` is what comes
/// after it, for the plan's ID, and `show` prints what that is. Returns the
/// plan, or the exit code if there is nothing left to do.
pub fn realise(
    o: &Opts,
    root: &str,
    installables: &[&str],
    more: &[String],
    show: impl FnOnce(&Plan, &Instances),
) -> Result<Result<(Plan, Instances), ExitCode>, String> {
    let json = o.has("--json");
    // Every build may use all CPUs, so half as many builds as CPUs is plenty.
    let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
    let jobs = o.count("--jobs")?.unwrap_or(cpus.div_ceil(2));
    let (cache, keys) = cache_and_keys(o)?;
    let store = StoreRoot::new(root);
    let fail = |e: BuildError| {
        if json {
            outln!(r#"{{"error":{{"code":"{}","message":{}}}}}"#, e.code(), json_str(&e.to_string()));
        } else {
            eprintln!("rhizo: {e}");
        }
        Ok(Err(ExitCode::from(if e.code() == "build.usage" { 2 } else { 1 })))
    };

    // Plan.
    let planned = (|| {
        let sandbox = Sandbox::detect(host::settings()?)?;
        // A dry run changes nothing in the store root, and neither does a plan
        // that turns out not to be the approved one.
        let import_root = (!o.has("--dry-run") && o.value("--plan").is_none()).then(|| root.into());
        let (import_cache, import_keys) = cache_and_keys(o).map_err(BuildError::Usage)?;
        let importer = import::builder(import_cache, import_keys, import_root);
        let instances = installable::instantiate(installables, importer)?;
        let targets = &instances.targets;
        let mut planner = Planner::new(&cache, &keys, &store, &sandbox, &instances.evaluated);
        if o.has("--rebuild") {
            for t in targets {
                planner.rebuild(t.drv_path.clone());
            }
        }
        for t in targets {
            planner.add_target(t)?;
        }
        // The sources have to stay until they are copied.
        Ok::<_, BuildError>((planner.finish(), sandbox, instances))
    })();
    let (plan, sandbox, instances) = match planned {
        Ok(p) => p,
        Err(e) => return fail(e),
    };
    let id = plan::id(root, [steps(&plan, &sandbox), more.to_vec()].concat());
    print_plan(&plan, &id, &sandbox, json);
    show(&plan, &instances);
    if !plan::is_approved(o, &id) {
        return Ok(Err(ExitCode::from(1)));
    }
    if o.has("--dry-run") {
        return Ok(Err(ExitCode::SUCCESS));
    }

    // Apply.
    let applied = realise::apply(&cache, &store, &sandbox, &plan, jobs, |ev| print_event(&ev, json));
    if let Err(e) = applied {
        return fail(e);
    }
    Ok(Ok((plan, instances)))
}

/// All that a plan does, for its ID.
fn steps(plan: &Plan, sandbox: &Sandbox) -> Vec<String> {
    let copy = |kind: &str, info: &NarInfo| {
        format!("{kind} {} {}", info.store_path, nixbase32::encode(&info.nar_hash))
    };
    let mut all: Vec<String> = plan.substitutions().map(|p| copy("substitute", &p.info)).collect();
    all.extend(plan.imports().map(|i| copy("import", i)));
    all.extend(plan.additions().map(|p| format!("add {p}")));
    all.extend(plan.builds().map(|b| format!("build {} with {:?}", b.drv_path, sandbox.shell)));
    for (drv, outputs) in &plan.targets {
        all.extend(outputs.values().map(|path| format!("want {path} of {drv}")));
    }
    all
}

fn print_plan(plan: &Plan, id: &str, sandbox: &Sandbox, json: bool) {
    let subs: Vec<_> = plan.substitutions().collect();
    let imports: Vec<_> = plan.imports().collect();
    let builds: Vec<_> = plan.builds().collect();
    let download: Option<u64> = subs.iter().map(|p| p.info.file_size).sum();
    if json {
        let list = |v: Vec<String>| v.join(",");
        let shell = sandbox.shell.as_ref().map_or("null".into(), |(p, sub)| json_str(&format!("{p}/{sub}")));
        outln!(
            r#"{{"plan":{{"id":"{id}","substitute":[{}],"add":[{}],"import":[{}],"build":[{}],"downloadSize":{},"sandbox":{{"tool":{},"binSh":{shell}}}}}}}"#,
            list(subs.iter().map(|p| json_str(&p.info.store_path.to_string())).collect()),
            list(plan.additions().map(|p| json_str(&p.to_string())).collect()),
            list(imports.iter().map(|i| json_str(&i.store_path.to_string())).collect()),
            list(builds.iter().map(|b| json_str(&b.drv_path.to_string())).collect()),
            download.map_or("null".into(), |n| n.to_string()),
            json_str(&sandbox.bwrap_version),
        );
        return;
    }
    let mib = |n: u64| n as f64 / (1024.0 * 1024.0);
    let dl = download.map_or("unknown size".into(), |n| format!("{:.1} MiB", mib(n)));
    outln!(
        "plan: substitute {} paths ({dl}), copy {} sources, import {} from the host store, build {} derivations",
        subs.len(),
        plan.additions().count(),
        imports.len(),
        builds.len()
    );
    for b in &builds {
        outln!("  build {}", b.drv_path);
    }
    if !builds.is_empty() {
        if let Some((p, sub)) = &sandbox.shell {
            outln!("  sandbox: {}, /bin/sh = {p}/{sub}", sandbox.bwrap_version);
        }
    }
    outln!("  apply exactly this with --plan={id}");
}

fn print_event(ev: &Event, json: bool) {
    let p = |s: &dyn std::fmt::Display| json_str(&s.to_string());
    match ev {
        Event::Fetching { path, file_size } if json => outln!(
            r#"{{"event":"fetching","path":{},"fileSize":{}}}"#,
            p(path),
            file_size.map_or("null".into(), |n| n.to_string())
        ),
        Event::Importing { path } if json => outln!(r#"{{"event":"importing","path":{}}}"#, p(path)),
        Event::Building { drv } if json => outln!(r#"{{"event":"building","drv":{}}}"#, p(drv)),
        Event::Log { drv, line } if json => {
            outln!(r#"{{"event":"log","drv":{},"line":{}}}"#, p(drv), json_str(line))
        }
        Event::Valid { path, nar_size } if json => {
            outln!(r#"{{"event":"valid","path":{},"narSize":{nar_size}}}"#, p(path))
        }
        Event::Building { drv } => eprintln!("building {drv}"),
        Event::Log { line, .. } => eprintln!("  | {line}"),
        Event::Fetching { .. } | Event::Importing { .. } | Event::Valid { .. } => {}
    }
}

pub fn drv_add(o: &Opts) -> Result<ExitCode, String> {
    let json = o.has("--json");
    let root = o.value("--store-root").ok_or("drv add: --store-root=DIR is required")?;
    if o.args.is_empty() {
        return Err(format!("drv add: expected a JSON file, or - for standard input\n\n{USAGE}"));
    }
    let store = StoreRoot::new(root);
    for file in &o.args {
        let text = match *file {
            "-" => std::io::read_to_string(std::io::stdin()),
            f => std::fs::read_to_string(f),
        };
        let text = text.map_err(|e| format!("cannot read {file}: {e}"))?;
        let v = rhizo_core::json::parse(&text).map_err(|e| format!("{file}: {e}"))?;
        match add::add(&store, &v, o.has("--dry-run")) {
            Ok(added) if json => {
                let outs: Vec<String> =
                    added.outputs.iter().map(|(n, p)| format!("{}:{}", json_str(n), json_str(p))).collect();
                let drv = json_str(&added.drv_path.to_string());
                outln!(r#"{{"drv":{drv},"outputs":{{{}}}}}"#, outs.join(","));
            }
            Ok(added) => outln!("{}", added.drv_path),
            Err(e) => {
                if json {
                    let message = json_str(&format!("{file}: {e}"));
                    outln!(r#"{{"error":{{"code":"{}","message":{message}}}}}"#, e.code());
                } else {
                    eprintln!("rhizo: {file}: {e}");
                }
                return Ok(ExitCode::from(1));
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}
