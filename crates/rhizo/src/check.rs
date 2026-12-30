//! `rhizo check`: type-checks Nix files.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::process::ExitCode;
use std::sync::atomic::{AtomicUsize, Ordering};

use rhizo_build::BuildError;
use rhizo_build::checkout::{self, Checkout};
use rhizo_build::index::{self, Ask};
use rhizo_build::installable::{self, Pinned};
use rhizo_core::flake_lock::LockFile;
use rhizo_core::flake_ref;
use rhizo_core::json::{self, Json};
use rhizo_core::{hash, nixbase32};
use rhizo_nix::ast::{Expr, Kind};
use rhizo_nix::{Diagnostic, LazyOptions, Names, Prelude, Session, Shape, position};

use crate::query::fail;
use crate::{Opts, USAGE, json_str};

/// The names of what nixpkgs has, and what kind of thing each is. A package is
/// a list of its attributes, without those that every derivation has.
const NAMES: &str = r#"pkgs: let
  try = v: let r = builtins.tryEval v; in if r.success then r.value else "error";
  common = builtins.attrNames (derivation { name = "a"; system = "b"; builder = "c"; }
    // (pkgs.stdenvNoCC.mkDerivation or (_: { })) { name = "a"; });
  # The version of Ruby is a set.
  package = v: if !builtins.isString (v.version or "") then "any" else
    map (n: if builtins.elem n (v.outputs or [ ]) then "^${n}" else n) (builtins.attrNames (removeAttrs v common));
  shape = inner: depth: v: let
    kind = try (if v.type or null == "derivation" then let p = package v; in builtins.deepSeq p p
      else builtins.typeOf v);
  in if kind != "set" then kind else if depth == 0 then inner v else builtins.mapAttrs (_: shape inner (depth - 1)) v;
  # Not of functions, nor of nixpkgs for other platforms.
  names = v: if v ? __functor || v ? fetchurl && v ? hello then "any" else
    { "" = builtins.concatStringsSep "\n" (builtins.attrNames v); };
  inside = inner: depth: builtins.mapAttrs (_: shape inner depth);
  any = _: "any";
in { inherit common; pkgs = inside names 0 pkgs // { config = "any"; }; lib = inside any 1 pkgs.lib; stdenv = inside any 1 pkgs.stdenv; }"#;

/// Changes when [`NAMES`] does.
const FORMAT: u32 = 4;

/// A type checker needs more stack than a thread has, but only for files that
/// are nested deeply. What isn't used costs nothing.
const ROUNDS: usize = 10;
pub const STACK: usize = 256 << 20;

/// Attributes that this many packages have are not listed for each. This keeps
/// the list small.
const COMMON: usize = 100;

fn strings(v: &Json) -> Vec<String> {
    v.as_array().into_iter().flatten().filter_map(|s| s.as_str().map(str::to_owned)).collect()
}

fn shape(v: &Json) -> Shape {
    match v {
        Json::Array(_) => Shape::Package(strings(v)),
        Json::Object(o) if o.contains_key("") => Shape::Names(o[""].as_str().unwrap_or_default().into()),
        Json::Object(o) => Shape::Set(o.iter().map(|(n, v)| (n.clone(), shape(v))).collect()),
        v => Shape::Kind(v.as_str().unwrap_or("any").to_owned()),
    }
}

/// The nixpkgs that a file is for: the one that it is in, or else the one that
/// the nearest `flake.lock` above it names, or that of the registry.
pub fn nixpkgs_for(file: &Path) -> Result<String, String> {
    let file = std::path::absolute(file).map_err(|e| format!("{}: {e}", file.display()))?;
    let registry = || "nixpkgs".to_owned();
    let Some(dir) = file.ancestors().skip(1).find(|d| d.join("flake.nix").exists()) else {
        return Ok(registry());
    };
    if checkout::is_nixpkgs(dir) {
        return Ok(dir.display().to_string());
    }
    let lock = dir.join("flake.lock");
    let Ok(text) = fs::read_to_string(&lock) else { return Ok(registry()) };
    let wrong = |e| format!("{}: {e}", lock.display());
    let lock = LockFile::parse(&text).map_err(wrong)?;
    let node = lock.resolve(&["nixpkgs".to_owned()]).map_err(wrong)?;
    let locked = node.and_then(|n| lock.nodes[n].locked.as_ref());
    Ok(locked.and_then(flake_ref::to_url).unwrap_or_else(registry))
}

/// A file in the index directory.
pub struct Kept {
    file: String,
    /// If the file is for something that changes, what it has to be for now.
    state: Option<String>,
}

impl Kept {
    /// `kind` is what it has, with its format.
    fn new(flake: &Pinned, kind: &str) -> Kept {
        Kept { file: format!("{}-{}.{kind}.json", flake.fingerprint(), installable::system()), state: None }
    }

    /// For a checkout with changes that `matter`, one file is used again.
    fn here(checkout: &Checkout, flake: &Pinned, kind: &str, matter: impl Fn(&str) -> bool) -> Kept {
        let kept = Kept::new(flake, kind);
        if !checkout.changed().any(matter) {
            return kept;
        }
        let root = nixbase32::encode(&hash::sha256(checkout.root.as_os_str().as_encoded_bytes()));
        Kept { file: format!("checkout-{root}.{kind}.json"), state: Some(kept.file) }
    }
}

/// What a file has, or else what `find` gives, which is kept there.
pub fn cached(kept: &Kept, find: impl FnOnce() -> Result<Json, BuildError>) -> Result<Json, BuildError> {
    let file = index::directory()?.join(&kept.file);
    match (fs::read_to_string(&file).ok().and_then(|s| json::parse(&s).ok()), &kept.state) {
        (Some(v), None) => return Ok(v),
        (Some(Json::Object(mut v)), Some(state)) if v.get("state").and_then(Json::as_str) == Some(state) => {
            if let Some(v) = v.remove("value") {
                return Ok(v);
            }
        }
        _ => {}
    }
    let v = find()?;
    fs::create_dir_all(index::directory()?)?;
    let tmp = file.with_extension(format!("tmp{}", std::process::id()));
    let state = |s: &String| format!(r#"{{"state":{},"value":{}}}"#, json_str(s), v.dump());
    fs::write(&tmp, kept.state.as_ref().map_or_else(|| v.dump(), state))?;
    fs::rename(&tmp, &file)?;
    Ok(v)
}

/// Evaluated once for each version of a flake, which takes about 15 seconds.
pub fn names(flake_ref: &str) -> Result<Names, BuildError> {
    if let Some(checkout) = Checkout::find(Path::new(flake_ref)) {
        return names_here(&checkout, flake_ref);
    }
    let (flake, system) = (Pinned::find(flake_ref)?, installable::system());
    let v = cached(&Kept::new(&flake, &format!("names{FORMAT}")), || {
        eprintln!("rhizo: listing what {flake_ref} has (once for each version)");
        Ok(shorten(crate::index::ask(&flake, &system, Ask::Apply(NAMES))?))
    })?;
    let kept = Kept::new(&flake, &options_kind());
    let options = crate::options::lazy(flake, kept, system, flake_ref.to_owned());
    Ok(to_names(&v, options))
}

fn options_kind() -> String {
    format!("options{}", crate::options::FORMAT)
}

/// `hello`, of `pkgs/by-name/he/hello/package.nix`.
fn package_of(file: &str) -> Option<&str> {
    file.strip_prefix("pkgs/by-name/")?.split('/').nth(1)
}

/// The names in a checkout of nixpkgs as it is now. Packages in `by-name` that
/// were changed are looked at each time, which is fast; other changes that
/// matter need another look at everything.
fn names_here(checkout: &Checkout, flake_ref: &str) -> Result<Names, BuildError> {
    let system = installable::system();
    let elsewhere = ["nixos/", "doc/", "ci/", ".github/"];
    let matters =
        |file: &str| package_of(file).is_none() && !elsewhere.iter().any(|dir| file.starts_with(dir));
    let flake = checkout.pinned(matters);
    let changed: BTreeSet<&str> = checkout.changed().filter_map(package_of).collect();
    let quoted: Vec<String> = changed.iter().map(|name| format!("\"{name}\"")).collect();
    let quoted = quoted.join(" ");
    let mut v = cached(&Kept::here(checkout, &flake, &format!("names{FORMAT}"), matters), || {
        eprintln!("rhizo: listing what {flake_ref} has (again after changes outside of pkgs/by-name)");
        let all = format!("pkgs: ({NAMES}) (removeAttrs pkgs [ {quoted} ])");
        let mut v = shorten(crate::index::ask(&flake, &system, Ask::Apply(&all))?);
        // This is kept, and they may have changed again when it is used.
        set_packages(&mut v, &changed, |_| Some(Json::String("any".into())));
        Ok(v)
    })?;
    if !changed.is_empty() {
        let some = format!(
            "pkgs: ({NAMES}) (builtins.intersectAttrs (pkgs.lib.genAttrs [ {quoted} ] (_: null)) pkgs
              // {{ inherit (pkgs) lib stdenv stdenvNoCC; }})"
        );
        // What is wrong in them is for the check to say.
        if let Ok(now) = crate::index::ask(&flake, &system, Ask::Apply(&some)) {
            set_packages(&mut v, &changed, |name| now.get("pkgs")?.get(name).cloned());
        }
    }
    let matters =
        |file: &str| ["nixos/modules/", "nixos/lib/", "lib/"].iter().any(|dir| file.starts_with(dir));
    let flake = checkout.pinned(matters);
    let kept = Kept::here(checkout, &flake, &options_kind(), matters);
    Ok(to_names(&v, crate::options::lazy(flake, kept, system, flake_ref.to_owned())))
}

/// Replaces some packages in what [`NAMES`] gives, or removes them.
fn set_packages(v: &mut Json, names: &BTreeSet<&str>, to: impl Fn(&str) -> Option<Json>) {
    let Json::Object(root) = v else { return };
    let Some(Json::Object(pkgs)) = root.get_mut("pkgs") else { return };
    for name in names {
        match to(name) {
            Some(package) => pkgs.insert((*name).to_owned(), package),
            None => pkgs.remove(*name),
        };
    }
}

fn to_names(v: &Json, options: LazyOptions) -> Names {
    let get = |k: &str| v.get(k).unwrap_or(&Json::Null);
    let [pkgs, lib, stdenv] = ["pkgs", "lib", "stdenv"].map(|k| shape(get(k)));
    Names { pkgs, lib, stdenv, common: strings(get("common")), options: Some(options) }
}

/// Moves attributes that many packages have from each package to `common`.
/// Not outputs: which packages have a `dev` output matters.
fn shorten(mut v: Json) -> Json {
    let Json::Object(root) = &mut v else { return v };
    let Some(Json::Object(pkgs)) = root.get_mut("pkgs") else { return v };
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for name in pkgs.values().flat_map(strings) {
        *counts.entry(name).or_default() += 1;
    }
    let outputs: Vec<String> = counts.keys().filter_map(|n| n.strip_prefix('^')).map(str::to_owned).collect();
    counts.retain(|n, count| *count >= COMMON && !n.starts_with('^') && !outputs.contains(n));
    for package in pkgs.values_mut() {
        if let Json::Array(names) = package {
            names.retain(|n| !n.as_str().is_some_and(|n| counts.contains_key(n)));
        }
    }
    if let Some(Json::Array(common)) = root.get_mut("common") {
        common.extend(counts.into_keys().map(Json::String));
    }
    v
}

/// Where nixpkgs keeps the packages of a set, and the type of their files.
const HOMES: [(&str, &str); 11] = [
    ("python-modules", "PythonPackage"),
    ("ocaml-modules", "OcamlPackage"),
    ("coq-modules", "CoqPackage"),
    ("rocq-modules", "RocqPackage"),
    ("octave-modules", "OctavePackage"),
    ("tcl-modules", "TclPackage"),
    ("kodi/addons", "KodiPackage"),
    ("fish/plugins", "FishPackage"),
    ("yazi/plugins", "YaziPackage"),
    ("mpv/scripts", "MpvPackage"),
    ("libretroPackages/cores", "LibretroPackage"),
];

/// Whether this is a function that gives a test with virtual machines.
fn is_test(mut e: &Expr) -> bool {
    if let Kind::Lambda(l) = &e.kind {
        e = &l.body;
    }
    loop {
        e = match &e.kind {
            Kind::Let(_, body) | Kind::With(_, body) | Kind::Assert(_, body) => body,
            Kind::Attrs(set) => return ["nodes", "testScript"].iter().all(|n| set.attrs.contains_key(*n)),
            _ => return false,
        }
    }
}

/// Whether nixpkgs lists this file as a module of NixOS. The others in that
/// directory are parts of modules, or only used by some configurations.
fn is_listed(file: &Path) -> bool {
    let list = |dir: &Path| {
        let list = fs::read_to_string(dir.join("module-list.nix")).ok()?;
        let file = file.strip_prefix(dir).ok()?.to_str()?;
        let names = [Some(file), file.strip_suffix("/default.nix")];
        Some(list.lines().filter_map(|l| l.trim().strip_prefix("./")).any(|l| names.contains(&Some(l))))
    };
    let modules = file.ancestors().find(|d| d.ends_with("nixos/modules"));
    modules.and_then(list).unwrap_or(false)
}

/// The type that a file should have, going by its name, if it doesn't say.
pub fn usual(file: &Path, parsed: &rhizo_nix::File) -> Option<&'static str> {
    // Files that aren't packages often take other arguments, such as `lib: …`.
    let takes_a_set = matches!(&parsed.root.kind, Kind::Lambda(l) if l.formals.is_some());
    if matches!(parsed.root.kind, Kind::Typed(..)) {
        return None;
    }
    let (name, dir) = (file.file_name()?, file.parent()?);
    if name == "flake.nix" {
        return Some("Flake");
    }
    let home = |dir: &Path| HOMES.iter().find(|(h, _)| dir.ends_with(h)).map(|(_, ty)| *ty);
    // `<home>/by-name/he/hello/package.nix`
    let by_name = dir.ancestors().nth(2).filter(|d| d.ends_with("by-name")).and_then(Path::parent);
    match (name.to_str()?, by_name) {
        ("package.nix", Some(set)) if !set.ends_with("pkgs") => Some(home(set).unwrap_or("ScopePackage")),
        ("package.nix", _) => Some("Package"),
        // `pkgs/kde/gear/kate/default.nix`
        ("default.nix", _) if dir.ancestors().nth(2)?.ends_with("pkgs/kde") => Some("KdePackage"),
        ("hardware-configuration.nix", _) => Some("NixosModule"),
        // nix-darwin has this too, but no file for the hardware.
        ("configuration.nix", _) if dir.join("hardware-configuration.nix").exists() => Some("NixosModule"),
        _ if takes_a_set && is_test(&parsed.root) => Some("Any -> NixosTest"),
        _ if is_listed(file) => Some("NixpkgsModule"),
        ("default.nix", _) => home(dir.parent()?),
        _ if takes_a_set => home(dir),
        _ => None,
    }
}

/// The errors in a file at `path`.
pub fn find(
    src: &str,
    path: &Path,
    session: &Session,
    expected: Option<&str>,
) -> Result<Vec<Diagnostic>, String> {
    match rhizo_nix::parse(src) {
        Ok(parsed) => {
            let ty = expected.or_else(|| usual(path, &parsed));
            let mut found = session.check(&parsed, src, Some(path), ty)?;
            // The caller of these gives many of them names of its own.
            if expected.is_none() && ty.is_some() && !path.ends_with("package.nix") {
                found.retain(|d| d.code != "type.no-package");
            }
            Ok(found)
        }
        Err(e) => {
            let (start, end) = (e.span.start, e.span.end);
            Ok(vec![Diagnostic { start, end, code: "syntax", message: e.message, fix: None }])
        }
    }
}

/// What is printed for one file, and how many errors it has.
fn check_file(
    file: &str,
    session: &Session,
    expected: Option<&str>,
    json: bool,
    fix: bool,
) -> Result<(String, [usize; 2]), String> {
    let src = fs::read(file).map_err(|e| format!("{file}: {e}"))?;
    let mut src = String::from_utf8(src).map_err(|_| format!("{file}: not UTF-8"))?;
    let mut found = find(&src, Path::new(file), session, expected)?;
    let (mut out, mut fixed) = (String::new(), 0);
    // A name that is fixed where it is defined is wrong where it is used, so
    // this takes more than one round.
    for _ in 0..ROUNDS {
        let mut end = 0;
        found.retain(|d| {
            let apart = d.start >= end;
            let fixable = fix && apart && d.fix.is_some();
            end = if fixable { d.end } else { end };
            fixable
        });
        let fixable = found;
        out += &show(file, &src, &fixable, json, true);
        fixed += fixable.len();
        // From the end, so that places before it stay the same.
        for d in fixable.iter().rev() {
            src.replace_range(d.start as usize..d.end as usize, d.fix.as_deref().unwrap_or_default());
        }
        found = find(&src, Path::new(file), session, expected)?;
        if fixable.is_empty() {
            break;
        }
    }
    if fixed > 0 {
        fs::write(file, &src).map_err(|e| format!("{file}: {e}"))?;
    }
    out += &show(file, &src, &found, json, false);
    Ok((out, [found.len(), fixed]))
}

fn show(file: &str, src: &str, found: &[Diagnostic], json: bool, fixed: bool) -> String {
    let mut out = String::new();
    for d in found {
        let ((line, column), (end_line, end_column)) = (position(src, d.start), position(src, d.end));
        if json {
            out += &format!(
                r#"{{"file":{},"line":{line},"column":{column},"endLine":{end_line},"endColumn":{end_column},"code":"{}","message":{}"#,
                json_str(file),
                d.code,
                json_str(&d.message)
            );
            if let Some(fix) = &d.fix {
                out += &format!(r#","fix":{},"fixed":{fixed}"#, json_str(fix));
            }
            out += "}\n";
        } else {
            let text = src.lines().nth(line - 1).unwrap_or_default();
            let to = if end_line == line { end_column } else { text.chars().count() + 1 };
            // Tabs stay, so that the marks are below what they mean.
            let indent: String =
                text.chars().take(column - 1).map(|c| if c == '\t' { c } else { ' ' }).collect();
            let marks = "^".repeat(to.saturating_sub(column).max(1));
            let how = if fixed { "fixed: " } else { "" };
            out += &format!(
                "{file}:{line}:{column}: {how}{} [{}]\n  {text}\n  {indent}{marks}\n",
                d.message, d.code
            );
        }
    }
    out
}

/// `rhizo check [--fix] [--nixpkgs=FLAKE] [--as=TYPE] <file.nix>...`
pub fn run(o: &Opts) -> Result<ExitCode, String> {
    let json = o.has("--json");
    if o.args.is_empty() {
        return Err(format!("check: expected a file\n\n{USAGE}"));
    }
    let (expected, fix) = (o.value("--as"), o.has("--fix"));
    let mut files = Vec::new();
    let mut known = BTreeMap::new();
    for file in &o.args {
        let nixpkgs = match o.value("--nixpkgs") {
            Some(flake) => flake.to_owned(),
            None => nixpkgs_for(Path::new(file))?,
        };
        if !known.contains_key(&nixpkgs) {
            match names(&nixpkgs) {
                Ok(n) => known.insert(nixpkgs.clone(), n),
                Err(e) => return fail(e, json),
            };
        }
        files.push((*file, nixpkgs));
    }
    let next = AtomicUsize::new(0);
    let work = || {
        let mut sessions = BTreeMap::new();
        let mut done = Vec::new();
        while let Some((file, nixpkgs)) = files.get(next.fetch_add(1, Ordering::Relaxed)) {
            let new = || Session::new(Prelude::new(Some(&known[nixpkgs])));
            let session = sessions.entry(nixpkgs).or_insert_with(new);
            done.push((*file, check_file(file, session, expected, json, fix)));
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
    let (mut errors, mut fixed) = (0, 0);
    for file in &o.args {
        let Some(result) = results.remove(file) else { continue };
        let (text, [left, done]) = result?;
        out!("{text}");
        errors += left;
        fixed += done;
    }
    let files = o.args.len();
    if json {
        outln!(r#"{{"summary":{{"files":{files},"errors":{errors},"fixed":{fixed}}}}}"#);
    } else if fix {
        outln!("{files} files, {fixed} errors fixed, {errors} left");
    } else {
        outln!("{files} files, {errors} errors");
    }
    Ok(ExitCode::from(if errors == 0 { 0 } else { 1 }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_files_are() {
        let parse = |src: &str| rhizo_nix::parse(src).expect("it parses");
        let (package, other) = (parse("{ lib }: lib"), parse("lib: lib"));
        for (file, ty) in [
            ("flake.nix", Some("Flake")),
            ("package.nix", Some("Package")),
            ("pkgs/by-name/he/hello/package.nix", Some("Package")),
            ("pkgs/development/tcl-modules/by-name/bl/blt/package.nix", Some("TclPackage")),
            ("pkgs/development/other-modules/by-name/bl/blt/package.nix", Some("ScopePackage")),
            ("pkgs/development/python-modules/numpy/default.nix", Some("PythonPackage")),
            ("pkgs/kde/gear/kate/default.nix", Some("KdePackage")),
            ("pkgs/applications/video/kodi/addons/jellyfin/default.nix", Some("KodiPackage")),
            ("pkgs/shells/fish/plugins/bass.nix", Some("FishPackage")),
            ("pkgs/shells/fish/plugins/default.nix", None),
            ("pkgs/shells/fish/default.nix", None),
            ("default.nix", None),
        ] {
            assert_eq!(usual(Path::new(file), &package), ty, "{file}");
        }
        assert_eq!(usual(Path::new("pkgs/shells/fish/plugins/aliases.nix"), &other), None);

        let test = parse("{ lib }: let a = 1; in { name = a; nodes = { }; testScript = lib; }");
        assert_eq!(usual(Path::new("tests/vm.nix"), &test), Some("Any -> NixosTest"));
        let modules = std::env::temp_dir().join(format!("rhizo-list-{}/nixos/modules", std::process::id()));
        fs::create_dir_all(&modules).unwrap();
        fs::write(
            modules.join("module-list.nix"),
            "[\n  ./services/web\n  ./programs/git.nix\n  ./system/default.nix\n]",
        )
        .unwrap();
        for (file, ty) in [
            ("services/web/default.nix", Some("NixpkgsModule")),
            ("services/web/options.nix", None),
            ("programs/git.nix", Some("NixpkgsModule")),
            ("system/default.nix", Some("NixpkgsModule")),
            ("hardware-configuration.nix", Some("NixosModule")),
            ("configuration.nix", None),
        ] {
            assert_eq!(usual(&modules.join(file), &package), ty, "{file}");
        }
        fs::write(modules.join("hardware-configuration.nix"), "").unwrap();
        assert_eq!(usual(&modules.join("configuration.nix"), &package), Some("NixosModule"));
        fs::remove_dir_all(modules.ancestors().nth(2).unwrap()).unwrap();
    }
}
