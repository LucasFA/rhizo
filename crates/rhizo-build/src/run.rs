//! Running programs from a store root (`rhizo run` and `rhizo shell`).
//!
//! What is built refers to `/nix/store`, and a store root is somewhere else.
//! So the program gets mounts of its own, made by bubblewrap, where the store
//! root's paths are in `/nix/store`, together with the host's if it has any.
//! All else is as outside: this is no sandbox.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use rhizo_core::StorePath;
use rhizo_core::store_root::StoreRoot;
use rhizo_eval::{CtxElem, Error, Eval, Value};

use crate::host::Target;
use crate::installable::{self, Instances};
use crate::{BuildError, cache_dir, sandbox};

/// Where programs are put if the caller names no store root. `rhizo clean`
/// removes them after a while.
pub fn default_root() -> Result<PathBuf, BuildError> {
    cache_dir("store")
}

/// A program, and what has to be there for it.
pub struct Program {
    pub path: String,
    pub instances: Instances,
    /// Store paths that aren't built.
    pub sources: Vec<StorePath>,
}

/// What `nix run` runs: the `program` of an app of the flake, or else the main
/// program of a package.
pub fn program(installable: &str, build: Option<rhizo_eval::Build>) -> Result<Program, BuildError> {
    let mut path = String::new();
    let mut sources = Vec::new();
    let instances = installable::evaluate(&[installable], build, false, |eval, flake, attr, _| {
        let system = installable::system();
        let app = match attr {
            [] => eval.select_path(flake, &["outputs", "apps", &system, "default"])?,
            attr => {
                let place = ["outputs", "apps", &system].into_iter().chain(attr.iter().map(String::as_str));
                eval.select_path(flake, &place.collect::<Vec<_>>())?
            }
        };
        let v = match app {
            Some(app) => app,
            None => installable::in_flake(eval, flake, attr, &system)?,
        };
        let (text, context) = match eval.derivation_path(&v)? {
            None => app_program(eval, &v)?,
            Some(_) => main_program(eval, &v)?,
        };
        path = text;
        let parse = |p: &str| StorePath::parse(p).map_err(|e| Error::new(e.to_string()));
        let mut targets = Vec::new();
        for element in context {
            match element {
                CtxElem::Built(drv, output) => {
                    let outputs = BTreeSet::from([output.to_string()]);
                    targets.push(Target { drv_path: parse(&drv)?, outputs });
                }
                CtxElem::Opaque(p) | CtxElem::Deep(p) => sources.push(parse(&p)?),
            }
        }
        Ok(targets)
    })?;
    Ok(Program { path, instances, sources })
}

/// The version begins at the first dash that no letter follows, as for Nix.
pub fn name_without_version(name: &str) -> &str {
    let version = name
        .match_indices('-')
        .find(|(i, _)| name[i + 1..].chars().next().is_some_and(|c| !c.is_ascii_alphabetic()));
    &name[..version.map_or(name.len(), |(i, _)| i)]
}

type Text = (String, BTreeSet<CtxElem>);

fn app_program(eval: &Eval, app: &Value) -> Result<Text, Box<Error>> {
    let kind = eval.select_path(app, &["type"])?.map(|t| eval.to_text(&t)).transpose()?;
    let program = eval.select_path(app, &["program"])?.filter(|_| kind.as_deref() == Some("app"));
    let program = program.ok_or_else(|| Error::new("this is neither an app nor a package"))?;
    eval.to_text_and_context(&program)
}

fn main_program(eval: &Eval, package: &Value) -> Result<Text, Box<Error>> {
    let text = |path: &[&str]| eval.select_path(package, path)?.map(|v| eval.to_text(&v)).transpose();
    let name = match (text(&["meta", "mainProgram"])?, text(&["pname"])?) {
        (Some(name), _) | (None, Some(name)) => name,
        (None, None) => name_without_version(&text(&["name"])?.unwrap_or_default()).to_owned(),
    };
    let out =
        eval.select_path(package, &["outPath"])?.ok_or_else(|| Error::new("a package has an outPath"))?;
    let (out, context) = eval.to_text_and_context(&out)?;
    Ok((format!("{out}/bin/{name}"), context))
}

/// Where `path`, which starts with `/nix/store`, is in the store root. Links
/// there lead to `/nix/store`, which isn't there from here.
pub fn real(store: &StoreRoot, path: &Path) -> PathBuf {
    let place = |path: &Path| store.root().join(path.strip_prefix("/").unwrap_or(path));
    let mut path = path.to_owned();
    // As many links as Linux follows.
    for _ in 0..40 {
        match fs::read_link(place(&path)) {
            Ok(target) => path = path.parent().unwrap_or(Path::new("/")).join(target),
            Err(_) => break,
        }
    }
    place(&path)
}

/// Fails if the store root doesn't have the program, and says which ones it has.
pub fn check(program: &str, store: &StoreRoot) -> Result<(), BuildError> {
    let path = Path::new(program);
    if !path.starts_with("/nix/store") || real(store, path).exists() {
        return Ok(());
    }
    let name = |path: &Path| path.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let dir = path.parent().map(|dir| real(store, dir));
    let others = dir.and_then(|dir| fs::read_dir(dir).ok()).into_iter().flatten();
    let mut others: Vec<_> = others.filter_map(|e| Some(name(&e.ok()?.path()))).collect();
    others.sort();
    let but = match others[..] {
        [] => String::new(),
        _ => format!(", but there are {}; `rhizo shell` can run them", others.join(", ")),
    };
    Err(BuildError::NoProgram(format!("there is no program {}{but}", name(path))))
}

/// The directories with the programs of `paths`, and of what these say that a
/// user of them needs too.
pub fn programs(store: &StoreRoot, paths: impl IntoIterator<Item = StorePath>) -> Vec<String> {
    let mut todo: Vec<StorePath> = paths.into_iter().collect();
    todo.reverse();
    let (mut seen, mut dirs) = (BTreeSet::new(), Vec::new());
    while let Some(path) = todo.pop() {
        if !seen.insert(path.clone()) {
            continue;
        }
        let real = store.real_path(&path);
        dirs.push(format!("{path}/bin"));
        let more = fs::read_to_string(real.join("nix-support/propagated-user-env-packages"));
        let more = more.unwrap_or_default();
        todo.extend(more.split_whitespace().rev().filter_map(|p| StorePath::parse(p).ok()));
    }
    dirs
}

/// A command that sees the store root's paths in `/nix/store`. The program and
/// its arguments are to be added.
pub fn command(store: &StoreRoot) -> Result<Command, BuildError> {
    let mut command = Command::new(sandbox::bwrap());
    let nix = fs::canonicalize(store.root().join("nix"))?;
    if Path::new("/nix/store").is_dir() {
        // Both, since the host's own programs may be in there. What is in both
        // is the same.
        command.args(["--dev-bind", "/", "/", "--overlay-src", "/nix/store", "--overlay-src"]);
        command.arg(nix.join("store")).args(["--ro-overlay", "/nix/store"]);
    } else {
        // `/nix` can't be made in the real `/`, but in a copy of it.
        for entry in fs::read_dir("/")? {
            let path = entry?.path();
            match fs::read_link(&path) {
                Ok(target) => command.arg("--symlink").arg(target).arg(path),
                Err(_) if path == Path::new("/nix") => &mut command,
                Err(_) => command.arg("--dev-bind-try").arg(&path).arg(&path),
            };
        }
        command.arg("--ro-bind").arg(nix).arg("/nix");
    }
    command.arg("--die-with-parent").arg("--");
    Ok(command)
}
