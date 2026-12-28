//! `rhizo run` and `rhizo shell`: programs from packages, without installing
//! them. `rhizo develop`: a shell with what is needed to build a package. What
//! they print is what the program prints, so they have no --json; `rhizo build
//! --dry-run --json` says what they would build.

use std::fs;
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use rhizo_build::installable::{self, Instances};
use rhizo_build::realise::{self, Event, Planner};
use rhizo_build::sandbox::Sandbox;
use rhizo_build::{BuildError, develop, host, import, run};
use rhizo_core::StorePath;
use rhizo_core::store_root::StoreRoot;

use crate::{Opts, USAGE, cache_and_keys};

/// `rhizo run <installable> [-- <argument>...]`, or with a program that the
/// store root has instead of the installable.
pub fn run(o: &Opts, args: &[&str]) -> Result<ExitCode, String> {
    let [installable] = o.args[..] else {
        return Err(format!("run: expected one installable\n\n{USAGE}"));
    };
    done((|| {
        let root = root(o)?;
        let is_file = installable.strip_prefix("/nix/store/").is_some_and(|path| path.contains('/'));
        let path = if is_file {
            // Perhaps this runs in a program that sees the store root already.
            if Path::new(installable).exists() {
                return Err(Command::new(installable).args(args).exec().into());
            }
            installable.to_owned()
        } else {
            let program = run::program(installable, builder(o, &root)?)?;
            realise(o, &root, &program.instances, &program.sources)?;
            program.path
        };
        run::check(&path, &root)?;
        Err(run::command(&root)?.arg(path).args(args).exec().into())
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
        let outputs = realise(o, &root, &instances, &[])?;
        let mut path = run::programs(&root, outputs).join(":");
        if let Ok(old) = std::env::var("PATH") {
            path = format!("{path}:{old}");
        }
        let shell = std::env::var("SHELL").unwrap_or("/bin/sh".into());
        let line = if args.is_empty() { vec![&*shell] } else { args.to_vec() };
        let mut command = run::command(&root)?;
        // bwrap itself is found with the old one.
        Err(command.args(["env", &format!("PATH={path}")]).args(line).exec().into())
    })())
}

/// `rhizo develop [<installable>] [-- <command> [<argument>...]]`
pub fn develop(o: &Opts, args: &[&str]) -> Result<ExitCode, String> {
    let installable = match o.args[..] {
        [] => ".",
        [one] => one,
        _ => return Err(format!("develop: expected one installable\n\n{USAGE}")),
    };
    done((|| {
        let root = root(o)?;
        let shell = develop::shell(installable, builder(o, &root)?, args.is_empty())?;
        let outputs = realise(o, &root, &shell.instances, &[])?;
        let mut script = develop::script(&shell, &root, &std::env::current_dir()?.join("outputs"))?;

        let mut bash = shell.builder;
        if args.is_empty() {
            bash = "bash".to_owned();
            // The last target is the Bash that people use, if there is one.
            if let Some(path) = outputs.last().filter(|_| shell.instances.targets.len() > 1) {
                script += &format!("PATH={path}/bin${{PATH:+:$PATH}}\n");
                bash = format!("{path}/bin/bash");
            }
            script += &format!("SHELL={bash}\n");
        }
        let file = std::env::temp_dir().join(format!("rhizo-develop-{}.sh", std::process::id()));
        let quoted = |s: &str| format!("'{}'", s.replace('\'', r"'\''"));
        script = format!("command rm -f {}\n{script}", quoted(&file.display().to_string()));
        if args.is_empty() {
            let own = r#"[ -n "$PS1" ] && [ -e ~/.bashrc ] && source ~/.bashrc"#;
            script = format!("{own}\nshopt -u expand_aliases\n{script}shopt -s expand_aliases\n");
        } else {
            let line: Vec<_> = args.iter().map(|a| quoted(a)).collect();
            script += &format!("exec {}\n", line.join(" "));
        }
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true).mode(0o600).open(&file)?.write_all(script.as_bytes())?;

        let mut command = run::command(&root)?;
        command.arg(&bash).args(args.is_empty().then_some("--rcfile")).arg(&file);
        Err(command.env("SHELL", &bash).exec().into())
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
) -> Result<Vec<StorePath>, BuildError> {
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
    Ok(plan.targets.iter().flat_map(|(_, outputs)| outputs.values().cloned()).collect())
}
