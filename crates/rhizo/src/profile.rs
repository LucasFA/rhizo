//! `rhizo install`, `remove`, `installed` and `undo`: the user's packages.

use std::process::ExitCode;

use rhizo_build::BuildError;
use rhizo_build::profile::{Generation, Package, Profile};
use rhizo_core::json::Json;

use crate::query::fail;
use crate::{Opts, USAGE, build};

/// `rhizo install <installable>...`
pub fn install(o: &Opts) -> Result<ExitCode, String> {
    if o.args.is_empty() {
        return Err(format!("install: expected an installable\n\n{USAGE}"));
    }
    let found = Profile::new(o.value("--profile")).and_then(|p| Ok((p.current()?, p)));
    let (base, profile) = match found {
        Ok(found) => found,
        Err(e) => return fail(e, o.has("--json")),
    };
    let store = profile.store_dir();
    let store = store.to_str().ok_or("install: the profile's path is not Unicode")?;
    // Who approves the plan has seen what was installed then.
    let after = format!("install after generation {}", base.as_ref().map_or(0, |g| g.number));
    let plan = match build::realise(o, store, &[after])? {
        Ok(plan) => plan,
        Err(code) => return Ok(code),
    };
    let mut packages = base.as_ref().map(|g| g.packages.clone()).unwrap_or_default();
    for (installable, (drv, outputs)) in o.args.iter().zip(&plan.targets) {
        let new = Package::new(installable, drv.clone(), outputs.values().cloned().collect());
        match packages.iter_mut().find(|p| p.name == new.name) {
            Some(old) => *old = new,
            None => packages.push(new),
        }
    }
    let change = format!("install {}", o.args.join(" "));
    done(o, &profile, profile.change(base.as_ref(), &change, packages))
}

/// `rhizo remove <name>...`
pub fn remove(o: &Opts) -> Result<ExitCode, String> {
    if o.args.is_empty() {
        return Err(format!("remove: expected the name of a package\n\n{USAGE}"));
    }
    with(o, |profile| {
        let base = profile.current()?;
        let mut packages = base.as_ref().map(|g| g.packages.clone()).unwrap_or_default();
        for name in &o.args {
            let Some(at) = packages.iter().position(|p| p.name == *name) else {
                let names: Vec<_> = packages.iter().map(|p| &*p.name).collect();
                let message = match names[..] {
                    [] => format!("{name} is not installed, and nothing else is"),
                    _ => format!("{name} is not installed, only {}", names.join(", ")),
                };
                return Err(BuildError::Profile { code: "profile.none", message });
            };
            packages.remove(at);
        }
        profile.change(base.as_ref(), &format!("remove {}", o.args.join(" ")), packages)
    })
}

/// `rhizo undo [--to=N]`
pub fn undo(o: &Opts) -> Result<ExitCode, String> {
    no_arguments(o, "undo")?;
    let number =
        |n: &str| n.parse().map_err(|_| format!("--to must be the number of a generation, not {n:?}"));
    let to = o.value("--to").map(number).transpose()?;
    with(o, |profile| profile.undo(to))
}

/// `rhizo installed [--all]`
pub fn installed(o: &Opts) -> Result<ExitCode, String> {
    no_arguments(o, "installed")?;
    let result = (|| {
        let profile = Profile::new(o.value("--profile"))?;
        let current = profile.current()?;
        let number = current.as_ref().map(|g| g.number);
        let all = if o.has("--all") { profile.generations()? } else { current.into_iter().collect() };
        if all.is_empty() && !o.has("--json") {
            outln!("nothing is installed");
        }
        for generation in &all {
            print(o, &profile, generation, number == Some(generation.number));
        }
        if o.has("--json") {
            outln!(r#"{{"summary":{{"generations":{}}}}}"#, all.len());
        }
        Ok(ExitCode::SUCCESS)
    })();
    result.or_else(|e| fail(e, o.has("--json")))
}

fn no_arguments(o: &Opts, command: &str) -> Result<(), String> {
    o.args.first().map_or(Ok(()), |a| Err(format!("{command}: unexpected argument {a:?}\n\n{USAGE}")))
}

fn with(o: &Opts, f: impl FnOnce(&Profile) -> Result<Generation, BuildError>) -> Result<ExitCode, String> {
    match Profile::new(o.value("--profile")) {
        Ok(profile) => done(o, &profile, f(&profile)),
        Err(e) => fail(e, o.has("--json")),
    }
}

fn done(o: &Opts, profile: &Profile, result: Result<Generation, BuildError>) -> Result<ExitCode, String> {
    let generation = match result {
        Ok(generation) => generation,
        Err(e) => return fail(e, o.has("--json")),
    };
    print(o, profile, &generation, true);
    let bin = profile.bin();
    let on_path = std::env::var_os("PATH").is_some_and(|path| std::env::split_paths(&path).any(|p| p == bin));
    if !on_path && !o.has("--json") {
        eprintln!("rhizo: add {} to your PATH to have the programs", bin.display());
    }
    Ok(ExitCode::SUCCESS)
}

fn print(o: &Opts, profile: &Profile, generation: &Generation, current: bool) {
    if o.has("--json") {
        let Json::Object(mut line) = generation.to_json() else { unreachable!("it is an object") };
        line.insert("current".into(), Json::Bool(current));
        line.insert(
            "bin".into(),
            Json::String(profile.directory(generation.number).join("bin").display().to_string()),
        );
        outln!(r#"{{"generation":{}}}"#, Json::Object(line).dump());
        return;
    }
    let mark = if current { " (current)" } else { "" };
    outln!("generation {}{mark}: {}", generation.number, generation.change);
    for package in &generation.packages {
        let of = |path: &str| package.paths.iter().any(|p| path.starts_with(&format!("{p}/")));
        let programs = generation.programs.iter().filter(|(_, path)| of(path));
        let programs: Vec<_> = programs.map(|(name, _)| name.as_str()).collect();
        let shown = match programs.len() {
            0 => "no programs".to_owned(),
            n if n > 8 => format!("{}, … ({n} programs)", programs[..8].join(", ")),
            _ => programs.join(", "),
        };
        outln!("  {}  {}: {shown}", package.name, package.installable);
    }
}
