//! `rhizo run` and `rhizo shell`: programs from packages, without installing
//! them. What they print is what the program prints, so they have no --json;
//! `rhizo build --dry-run --json` says what they would build.

use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::ExitCode;

use rhizo_build::installable::{self, Instances};
use rhizo_build::realise::{self, Event, Planner};
use rhizo_build::sandbox::Sandbox;
use rhizo_build::{BuildError, host, import, run};
use rhizo_core::StorePath;
use rhizo_core::store_root::StoreRoot;

use crate::{Opts, USAGE, cache_and_keys};

/// `rhizo run <installable> [-- <argument>...]`
pub fn run(o: &Opts, args: &[&str]) -> Result<ExitCode, String> {
    let [installable] = o.args[..] else {
        return Err(format!("run: expected one installable\n\n{USAGE}"));
    };
    done((|| {
        let root = root(o)?;
        let program = run::program(installable, builder(o, &root)?)?;
        let (sandbox, _) = realise(o, &root, &program.instances, &program.sources)?;
        program.check(&root)?;
        let mut command = run::command(&sandbox, &root)?;
        Err(command.arg(program.path).args(args).exec().into())
    })())
}

/// `rhizo shell <installable>... [-- <command> [<argument>...]]`
pub fn shell(o: &Opts, args: &[&str]) -> Result<ExitCode, String> {
    if o.args.is_empty() {
        return Err(format!("shell: expected an installable\n\n{USAGE}"));
    }
    done((|| {
        let root = root(o)?;
        let instances = installable::instantiate(&o.args, builder(o, &root)?)?;
        let (sandbox, outputs) = realise(o, &root, &instances, &[])?;
        let mut path = run::programs(&root, outputs).join(":");
        if let Ok(old) = std::env::var("PATH") {
            path = format!("{path}:{old}");
        }
        let shell = std::env::var("SHELL").unwrap_or("/bin/sh".into());
        let line = if args.is_empty() { vec![&*shell] } else { args.to_vec() };
        let mut command = run::command(&sandbox, &root)?;
        // bwrap itself is found with the old one.
        Err(command.args(["env", &format!("PATH={path}")]).args(line).exec().into())
    })())
}

fn done(result: Result<ExitCode, BuildError>) -> Result<ExitCode, String> {
    result.or_else(|e| {
        eprintln!("rhizo: {e}");
        Ok(ExitCode::from(if e.code() == "build.usage" { 2 } else { 1 }))
    })
}

fn root(o: &Opts) -> Result<StoreRoot, BuildError> {
    let root = o.value("--store-root").map_or_else(run::default_root, |dir| Ok(PathBuf::from(dir)))?;
    let root = StoreRoot::new(root);
    root.prepare()?;
    Ok(root)
}

/// For import from derivation.
fn builder(o: &Opts, root: &StoreRoot) -> Result<Option<rhizo_eval::Build>, BuildError> {
    let (cache, keys) = cache_and_keys(o).map_err(BuildError::Usage)?;
    Ok(import::builder(cache, keys, Some(root.root().to_owned())))
}

/// Builds or downloads what is needed, and says so if it is something. Returns
/// the paths that were asked for.
fn realise(
    o: &Opts,
    root: &StoreRoot,
    instances: &Instances,
    sources: &[StorePath],
) -> Result<(Sandbox, Vec<StorePath>), BuildError> {
    let (cache, keys) = cache_and_keys(o).map_err(BuildError::Usage)?;
    let sandbox = Sandbox::detect(host::settings()?)?;
    let mut planner = Planner::new(&cache, &keys, root, &sandbox, &instances.evaluated);
    for target in &instances.targets {
        planner.add_target(target)?;
    }
    sources.iter().try_for_each(|path| planner.need_path(path))?;
    let plan = planner.finish();
    let (fetched, built) = (plan.substitutions().count(), plan.builds().count());
    if fetched + built > 0 {
        let size: u64 = plan.substitutions().filter_map(|p| p.info.file_size).sum();
        eprintln!("rhizo: to download: {fetched} ({} MiB), to build: {built}", size >> 20);
    }
    let jobs = std::thread::available_parallelism().map_or(1, |n| n.get()).div_ceil(2);
    realise::apply(&cache, root, &sandbox, &plan, jobs, |event| match event {
        Event::Building { drv } => eprintln!("rhizo: building {drv}"),
        Event::Log { line, .. } => eprintln!("  | {line}"),
        _ => {}
    })?;
    let outputs = plan.targets.iter().flat_map(|(_, outputs)| outputs.values().cloned()).collect();
    Ok((sandbox, outputs))
}
