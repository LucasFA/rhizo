//! `rhizo module`: queries about the modules of NixOS.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::{fs, io};

use rhizo_build::index::{parse_attr, show_attr};
use rhizo_build::source::{self, Flake};
use rhizo_nix::{Use, UseKind, position, uses};

use crate::check::{STACK, nixpkgs_for};
use crate::query::fail;
use crate::{Opts, USAGE, json_str};

/// The files to look in, each with what to call it.
type Files = Vec<(PathBuf, String)>;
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

/// The uses in one file, or `None` if it is not
/// valid Nix. Most files don't have the name at all, and aren't parsed.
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
    let mut flake: Option<Flake> = None;
    if paths.is_empty() {
        let root = match (o.value("--nixpkgs"), checkout()) {
            (None, Some(dir)) => dir,
            (given, _) => {
                let given =
                    given.map_or_else(|| nixpkgs_for(Path::new("flake.nix")), |f| Ok(f.to_owned()))?;
                match source::directory().and_then(|dir| source::find(&given, &dir)) {
                    Ok(found) => flake.insert(found).path.clone(),
                    Err(e) => return fail(e, json),
                }
            }
        };
        let nixos = root.join("nixos");
        collect(&nixos, "nixos", &mut files).map_err(|e| format!("{}: {e}", nixos.display()))?;
    } else if o.has("--nixpkgs") {
        return Err("module rdeps: --nixpkgs has no meaning with paths".into());
    }
    for path in paths {
        collect(Path::new(path), path, &mut files).map_err(|e| format!("{path}: {e}"))?;
    }
    files.sort_by(|a, b| a.1.cmp(&b.1));
    files.dedup();

    let next = AtomicUsize::new(0);
    let work = || {
        let mut done = Vec::new();
        while let Some((file, name)) = files.get(next.fetch_add(1, Ordering::Relaxed)) {
            match uses_in(file, &option) {
                Ok(Some(uses)) if uses.is_empty() => {}
                uses => done.push((name, uses)),
            }
        }
        done
    };
    let jobs = std::thread::available_parallelism().map_or(1, |n| n.get()).min(files.len().max(1));
    let mut found: Vec<_> = std::thread::scope(|s| {
        let spawn = |_| std::thread::Builder::new().stack_size(STACK).spawn_scoped(s, work);
        let threads: Result<Vec<_>, _> = (0..jobs).map(spawn).collect();
        let threads = threads.map_err(|e| format!("cannot start a thread: {e}"))?;
        Ok::<_, String>(threads.into_iter().flat_map(|t| t.join().expect("the search panicked")).collect())
    })?;
    found.sort_by_key(|(name, _)| *name);

    let (mut declared, mut users, mut unparsed) = (0, 0, Vec::new());
    let mut lines = Vec::new();
    for (file, uses) in found {
        let Some(mut uses) = uses.map_err(|e| format!("{file}: {e}"))? else {
            unparsed.push(file);
            continue;
        };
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
