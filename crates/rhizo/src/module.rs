//! `rhizo module`: queries about the modules of NixOS.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::{fs, io};

use rhizo_build::BuildError;
use rhizo_build::index::{parse_attr, show_attr};
use rhizo_build::source::{self, Flake};
use rhizo_nix::{Use, UseKind, position, uses};

use crate::check::nixpkgs_for;
use crate::query::fail;
use crate::{Opts, USAGE, json_str, threads};

/// The files to look in, each with what to call it.
pub type Files = Vec<(PathBuf, String)>;
/// With their lines and columns.
type Places = Vec<(Use, (usize, usize))>;

/// Adds the Nix files below `path`. Links are not followed.
fn collect(path: &Path, name: &str, files: &mut Files) -> io::Result<()> {
    if !path.is_dir() {
        files.push((path.to_owned(), name.to_owned()));
        return Ok(());
    }
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let (kind, file) = (entry.file_type()?, entry.file_name());
        let Some(file) = file.to_str().filter(|f| !f.starts_with('.')) else { continue };
        if kind.is_dir() || kind.is_file() && file.ends_with(".nix") {
            let name =
                if name == "." { file.to_owned() } else { format!("{}/{file}", name.trim_end_matches('/')) };
            collect(&entry.path(), &name, files)?;
        }
    }
    Ok(())
}

/// The nixpkgs around the current directory, if it is in one.
fn checkout() -> Option<PathBuf> {
    let here = std::env::current_dir().ok()?;
    here.ancestors().find(|d| d.join("nixos/modules/module-list.nix").exists()).map(Path::to_owned)
}

/// A nixpkgs to look in.
pub struct Nixpkgs {
    pub root: PathBuf,
    /// What to call it for [`crate::check::names`].
    pub name: String,
    _flake: Option<Flake>,
}

/// The one that `--nixpkgs` names, or that we are in, or that `check` would
/// take for a file here.
pub fn nixpkgs(o: &Opts) -> Result<Result<Nixpkgs, BuildError>, String> {
    let name = match (o.value("--nixpkgs"), checkout()) {
        (None, Some(root)) => {
            return Ok(Ok(Nixpkgs { name: root.display().to_string(), root, _flake: None }));
        }
        (Some(flake), _) => flake.to_owned(),
        (None, None) => nixpkgs_for(Path::new("flake.nix"))?,
    };
    let found = source::directory().and_then(|dir| source::find(&name, &dir));
    Ok(found.map(|flake| Nixpkgs { root: flake.path.clone(), name, _flake: Some(flake) }))
}

/// The files of NixOS in a nixpkgs, called `nixos/…`.
pub fn nixos_files(root: &Path) -> Result<Files, String> {
    let (nixos, mut files) = (root.join("nixos"), Vec::new());
    collect(&nixos, "nixos", &mut files).map_err(|e| format!("{}: {e}", nixos.display()))?;
    Ok(files)
}

/// The uses in one file, or `None` if it is not valid Nix. Most files don't have the name at all, and aren't parsed.
fn uses_in(file: &Path, option: &[String]) -> io::Result<Option<Places>> {
    let bytes = fs::read(file)?;
    let src = String::from_utf8_lossy(&bytes);
    if !option.iter().all(|name| src.contains(name)) {
        return Ok(Some(Vec::new()));
    }
    let Ok(parsed) = rhizo_nix::parse(&src) else { return Ok(None) };
    let place = |u: Use| {
        let at = position(&src, u.span.start);
        (u, at)
    };
    Ok(Some(uses(&parsed, option).into_iter().map(place).collect()))
}

/// `rhizo module rdeps [--nixpkgs=FLAKE] <option> [<path>...]`
pub fn rdeps(o: &Opts) -> Result<ExitCode, String> {
    let json = o.has("--json");
    let (option, paths) =
        o.args.split_first().ok_or_else(|| format!("module rdeps: expected an option\n\n{USAGE}"))?;
    let option = parse_attr(option).ok_or_else(|| format!("{option:?} is not the name of an option"))?;
    let asked = show_attr(&option);
    let mut files = Vec::new();
    // Keeps a copy of uncommitted files as long as it is needed.
    let source;
    if paths.is_empty() {
        source = match nixpkgs(o)? {
            Ok(found) => found,
            Err(e) => return fail(e, json),
        };
        files = nixos_files(&source.root)?;
    } else if o.has("--nixpkgs") {
        return Err("module rdeps: --nixpkgs has no meaning with paths".into());
    }
    for path in paths {
        collect(Path::new(path), path, &mut files).map_err(|e| format!("{path}: {e}"))?;
    }
    files.sort_by(|a, b| a.1.cmp(&b.1));
    files.dedup();

    let found = threads::each(&files, || (), |(), (file, _)| uses_in(file, &option))?;

    let (mut declared, mut users, mut unparsed) = (0, 0, Vec::new());
    let mut lines = Vec::new();
    for ((_, file), uses) in files.iter().zip(found) {
        let Some(mut uses) = uses.map_err(|e| format!("{file}: {e}"))? else {
            unparsed.push(file);
            continue;
        };
        if uses.is_empty() {
            continue;
        }
        // What a module does with its own options is no dependency.
        if uses.iter().any(|(u, _)| u.kind == UseKind::Declares) {
            uses.retain(|(u, _)| u.kind == UseKind::Declares);
            declared += 1;
        } else {
            users += 1;
        }
        lines.extend(uses.into_iter().map(|(u, at)| (u, file, at)));
    }
    // The declarations first.
    lines.sort_by_key(|(u, ..)| u.kind != UseKind::Declares);
    for (u, file, (line, column)) in lines {
        let kind = match u.kind {
            UseKind::Declares => "declares",
            UseKind::Sets => "sets",
            UseKind::Reads => "reads",
            UseKind::Names => "names",
        };
        let option = show_attr(&u.option);
        if json {
            outln!(
                r#"{{"file":{},"line":{line},"column":{column},"kind":"{kind}","option":{}}}"#,
                json_str(file),
                json_str(&option)
            );
        } else {
            outln!("{file}:{line}:{column}: {kind} {option}");
        }
    }
    if json {
        let unparsed: Vec<String> = unparsed.iter().map(|f| json_str(f)).collect();
        outln!(
            r#"{{"summary":{{"option":{},"files":{},"declared":{declared},"users":{users},"unparsed":[{}]}}}}"#,
            json_str(&asked),
            files.len(),
            unparsed.join(",")
        );
    } else {
        for file in unparsed {
            eprintln!("rhizo: {file} is not valid Nix, and was left out");
        }
        let where_from = if declared == 0 { "; none of them declares it" } else { "" };
        outln!("{users} of {} files use {asked}{where_from}", files.len());
    }
    Ok(ExitCode::from(if declared + users == 0 { 1 } else { 0 }))
}
