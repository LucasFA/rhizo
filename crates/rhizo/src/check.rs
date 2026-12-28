//! `rhizo check`: type-checks Nix files.

use std::collections::BTreeMap;
use std::fs;
use std::process::ExitCode;
use std::sync::atomic::{AtomicUsize, Ordering};

use rhizo_build::BuildError;
use rhizo_build::host::{self, Eval};
use rhizo_build::index;
use rhizo_core::json::{self, Json};
use rhizo_nix::{Prelude, Shape, position};

use crate::query::fail;
use crate::{Opts, USAGE, json_str};

/// The names of what nixpkgs has, and what kind of thing each is.
const NAMES: &str = r#"pkgs: let
  try = v: let r = builtins.tryEval v; in if r.success then r.value else "error";
  # The version of Ruby is a set.
  package = v: if builtins.isString (v.version or "") then "drv" else "any";
  shape = depth: v: let
    kind = try (if v.type or null == "derivation" then package v else builtins.typeOf v);
  in if kind != "set" then kind else if depth == 0 then "any" else builtins.mapAttrs (_: shape (depth - 1)) v;
  inside = depth: builtins.mapAttrs (_: shape depth);
in { pkgs = inside 0 pkgs; lib = inside 1 pkgs.lib; stdenv = inside 1 pkgs.stdenv; }"#;

/// Changes when [`NAMES`] does.
const FORMAT: u32 = 2;

/// A type checker needs more stack than a thread has, but only for files that
/// are nested deeply. What isn't used costs nothing.
const STACK: usize = 256 << 20;

type Names = BTreeMap<String, Shape>;

fn shape(v: &Json) -> Shape {
    match v {
        Json::Object(o) => Shape::Set(o.iter().map(|(n, v)| (n.clone(), shape(v))).collect()),
        v => Shape::Kind(v.as_str().unwrap_or("any").to_owned()),
    }
}

/// Evaluated once for each version of a flake, which takes about 15 seconds.
fn names(flake_ref: &str) -> Result<Names, BuildError> {
    let (flake, system) = (host::lock_flake(flake_ref)?, host::system()?);
    let file = index::directory()?.join(format!("{}-{system}.names{FORMAT}.json", flake.fingerprint));
    let cached = fs::read_to_string(&file).ok().and_then(|s| json::parse(&s).ok());
    let v = match cached {
        Some(v) => v,
        None => {
            eprintln!("rhizo: listing what {flake_ref} has (once for each version)");
            let expr = format!(
                "({NAMES}) (builtins.getFlake {}).legacyPackages.{}",
                json_str(&flake.url),
                json_str(&system)
            );
            let v = match host::eval(&expr)? {
                Eval::Value(v) => v,
                Eval::Failed(e) => return Err(BuildError::Host(format!("{flake_ref}: {e}"))),
            };
            fs::create_dir_all(index::directory()?)?;
            let tmp = file.with_extension(format!("tmp{}", std::process::id()));
            fs::write(&tmp, v.dump())?;
            fs::rename(&tmp, &file)?;
            v
        }
    };
    match shape(&v) {
        Shape::Set(names) => Ok(names),
        Shape::Kind(_) => Err(BuildError::Host(format!("{} is not an object", file.display()))),
    }
}

/// What is printed for one file, and how many errors it has.
fn check_file(
    file: &str,
    prelude: &Prelude,
    expected: Option<&str>,
    json: bool,
) -> Result<(String, usize), String> {
    let src = fs::read(file).map_err(|e| format!("{file}: {e}"))?;
    let src = String::from_utf8(src).map_err(|_| format!("{file}: not UTF-8"))?;
    let found = match rhizo_nix::parse(&src) {
        Ok(parsed) => rhizo_nix::check(&parsed, &src, prelude, expected)?,
        Err(e) => vec![rhizo_nix::Diagnostic {
            start: e.span.start,
            end: e.span.end,
            code: "syntax",
            message: e.message,
        }],
    };
    let mut out = String::new();
    for d in &found {
        let ((line, column), (end_line, end_column)) = (position(&src, d.start), position(&src, d.end));
        if json {
            out += &format!(
                r#"{{"file":{},"line":{line},"column":{column},"endLine":{end_line},"endColumn":{end_column},"code":"{}","message":{}}}"#,
                json_str(file),
                d.code,
                json_str(&d.message)
            );
            out.push('\n');
        } else {
            let text = src.lines().nth(line - 1).unwrap_or_default();
            let to = if end_line == line { end_column } else { text.chars().count() + 1 };
            // Tabs stay, so that the marks are below what they mean.
            let indent: String =
                text.chars().take(column - 1).map(|c| if c == '\t' { c } else { ' ' }).collect();
            let marks = "^".repeat(to.saturating_sub(column).max(1));
            out +=
                &format!("{file}:{line}:{column}: {} [{}]\n  {text}\n  {indent}{marks}\n", d.message, d.code);
        }
    }
    Ok((out, found.len()))
}

/// `rhizo check [--nixpkgs=FLAKE] [--as=TYPE] <file.nix>...`
pub fn run(o: &Opts) -> Result<ExitCode, String> {
    let json = o.has("--json");
    if o.args.is_empty() {
        return Err(format!("check: expected a file\n\n{USAGE}"));
    }
    let expected = o.value("--as");
    let names = match names(o.value("--nixpkgs").unwrap_or("nixpkgs")) {
        Ok(n) => n,
        Err(e) => return fail(e, json),
    };
    let next = AtomicUsize::new(0);
    let work = || {
        let prelude = Prelude::new(Some(&names));
        let mut done = Vec::new();
        while let Some(file) = o.args.get(next.fetch_add(1, Ordering::Relaxed)) {
            done.push((*file, check_file(file, &prelude, expected, json)));
        }
        done
    };
    let jobs = std::thread::available_parallelism().map_or(1, |n| n.get()).min(o.args.len());
    let mut results: BTreeMap<&str, _> = std::thread::scope(|s| {
        let spawn = |_| std::thread::Builder::new().stack_size(STACK).spawn_scoped(s, work);
        let threads: Result<Vec<_>, _> = (0..jobs).map(spawn).collect();
        let threads = threads.map_err(|e| format!("cannot start a thread: {e}"))?;
        Ok::<_, String>(threads.into_iter().flat_map(|t| t.join().expect("the checker panicked")).collect())
    })?;
    let mut errors = 0;
    for file in &o.args {
        let Some(result) = results.remove(file) else { continue };
        let (text, n) = result?;
        out!("{text}");
        errors += n;
    }
    let files = o.args.len();
    if json {
        outln!(r#"{{"summary":{{"files":{files},"errors":{errors}}}}}"#);
    } else {
        outln!("{files} files, {errors} errors");
    }
    Ok(ExitCode::from(if errors == 0 { 0 } else { 1 }))
}
