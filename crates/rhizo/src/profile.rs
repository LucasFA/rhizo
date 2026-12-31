//! `rhizo install`, `upgrade`, `remove`, `installed` and `undo`: the user's packages.

use std::process::ExitCode;

use rhizo_build::BuildError;
use rhizo_build::installable::Instances;
use rhizo_build::profile::{self, Generation, Package, Profile};
use rhizo_build::realise::Plan;
use rhizo_core::json::Json;

use crate::query::fail;
use crate::{Opts, USAGE, build, json_str};

/// `rhizo install <installable>...`
pub fn install(o: &Opts) -> Result<ExitCode, String> {
    if o.args.is_empty() {
        return Err(format!("install: expected an installable\n\n{USAGE}"));
    }
    let (profile, base) = match open(o) {
        Ok(found) => found,
        Err(e) => return fail(e, o.has("--json")),
    };
    put(o, &profile, base, &o.args, "install")
}

/// `rhizo upgrade [<name>...]`
pub fn upgrade(o: &Opts) -> Result<ExitCode, String> {
    let found = open(o).and_then(|(profile, base)| {
        let packages = base.as_ref().map_or(&[][..], |g| &g.packages);
        o.args.iter().try_for_each(|name| position(packages, name).map(drop))?;
        Ok((profile, base))
    });
    let (profile, base) = match found {
        Ok(found) => found,
        Err(e) => return fail(e, o.has("--json")),
    };
    let packages = base.as_ref().map(|g| g.packages.clone()).unwrap_or_default();
    // A store path stays what it is.
    let chosen = |p: &&Package| p.locked.is_some() && (o.args.is_empty() || o.args.contains(&&*p.name));
    let installables: Vec<&str> = packages.iter().filter(chosen).map(|p| &*p.installable).collect();
    match (base, installables.is_empty()) {
        (Some(base), true) => done(o, &profile, Ok(base)),
        (None, true) => fail(
            BuildError::Profile { code: "profile.none", message: "nothing is installed".into() },
            o.has("--json"),
        ),
        (base, false) => put(o, &profile, base, &installables, "upgrade"),
    }
}

fn open(o: &Opts) -> Result<(Profile, Option<Generation>), BuildError> {
    let profile = Profile::new(o.value("--profile"))?;
    let current = profile.current()?;
    Ok((profile, current))
}

/// Builds packages and adds them, in the place of those with the same name.
fn put(
    o: &Opts,
    profile: &Profile,
    base: Option<Generation>,
    installables: &[&str],
    command: &str,
) -> Result<ExitCode, String> {
    let store = profile.store_dir();
    let store = store.to_str().ok_or("the profile's path is not Unicode")?;
    // Who approves the plan has seen what was installed then.
    let after = format!("{command} after generation {}", base.as_ref().map_or(0, |g| g.number));
    let old = base.as_ref().map_or(&[][..], |g| &g.packages);
    let show = |plan: &Plan, instances: &Instances| print_changes(o, old, &with_new(old, plan, instances));
    let (plan, instances) = match build::realise(o, store, installables, &[after], show)? {
        Ok(done) => done,
        Err(code) => return Ok(code),
    };
    let change = [&[command], &o.args[..]].concat().join(" ");
    done(o, profile, profile.change(base.as_ref(), &change, with_new(old, &plan, &instances)))
}

/// What is installed once a plan is done.
fn with_new(old: &[Package], plan: &Plan, instances: &Instances) -> Vec<Package> {
    let mut packages = old.to_vec();
    for (origin, (drv, outputs)) in instances.origins.iter().zip(&plan.targets) {
        let new = Package::new(origin, drv.clone(), outputs.values().cloned().collect());
        match packages.iter_mut().find(|p| p.name == new.name) {
            Some(old) => *old = new,
            None => packages.push(new),
        }
    }
    packages
}

/// Says which packages a plan adds or replaces, and their versions.
fn print_changes(o: &Opts, old: &[Package], new: &[Package]) {
    let changes = profile::changes(old, new);
    if changes.is_empty() && !o.has("--json") {
        outln!("  no package changes");
    }
    for (before, after) in changes {
        let (name, version) = (&after.name, after.version());
        let kind = match before.map(Package::version) {
            None => "added",
            Some(before) if before != version => "changed",
            Some(_) => "rebuilt",
        };
        if o.has("--json") {
            let before = before.map_or("null".into(), |p| json_str(p.version()));
            outln!(
                r#"{{"package":{{"name":{},"kind":"{kind}","before":{before},"after":{}}}}}"#,
                json_str(name),
                json_str(version)
            );
            continue;
        }
        let shown = |v: &str| if v.is_empty() { "no version".to_owned() } else { v.to_owned() };
        let what = match before {
            Some(before) if kind == "changed" => format!("{} → {}", shown(before.version()), shown(version)),
            _ => shown(version),
        };
        outln!("  {kind:<8} {name}  {what}");
    }
}

fn position(packages: &[Package], name: &str) -> Result<usize, BuildError> {
    packages.iter().position(|p| p.name == name).ok_or_else(|| {
        let names: Vec<_> = packages.iter().map(|p| &*p.name).collect();
        let message = match names[..] {
            [] => format!("{name} is not installed, and nothing else is"),
            _ => format!("{name} is not installed, only {}", names.join(", ")),
        };
        BuildError::Profile { code: "profile.none", message }
    })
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
            packages.remove(position(&packages, name)?);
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
        let version = package.version();
        let version = if version.is_empty() { String::new() } else { format!(" {version}") };
        outln!("  {}{version}  {}: {shown}", package.name, package.installable);
    }
}
