//! `rhizo check`: type-checks Nix files.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::process::ExitCode;

use rhizo_build::BuildError;
use rhizo_build::checkout::{self, Checkout};
use rhizo_build::index::{self, Ask};
use rhizo_build::installable::{self, Pinned};
use rhizo_core::flake_lock::LockFile;
use rhizo_core::flake_ref;
use rhizo_core::json::{self, Json};
use rhizo_core::{hash, nixbase32};
use rhizo_nix::ast::{Expr, Kind, Name};
use rhizo_nix::{Diagnostic, LazyOptions, Names, Prelude, Session, Shape, nested, position};

use crate::query::fail;
use crate::{Opts, USAGE, json_str, threads};

/// The names of what nixpkgs has, and what kind of thing each is. A package is
/// a list of its attributes, without those that every derivation has. `nested`
/// says where there are sets inside of other things.
const NAMES: &str = r#"nested: pkgs: let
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
  at = path: builtins.foldl' (v: n: v.${n} or null) pkgs (builtins.filter builtins.isString (builtins.split "[.]" path));
in { inherit common; pkgs = inside names 0 pkgs // { config = "any"; };
  nested = inside names 0 (builtins.listToAttrs (map (name: { inherit name; value = at name; }) nested)); lib = inside any 1 pkgs.lib; stdenv = inside any 1 pkgs.stdenv; }"#;

/// Changes when [`NAMES`] does.
const FORMAT: u32 = 5;

/// How often a file is checked again after fixes.
const ROUNDS: usize = 10;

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

/// [`NAMES`] for the sets that the checker knows.
fn names_of() -> String {
    let nested: Vec<String> = nested().map(|set| format!("\"{set}\"")).collect();
    format!("({NAMES}) [ {} ]", nested.join(" "))
}

/// Evaluated once for each version of a flake, which takes about 15 seconds.
pub fn names(flake_ref: &str) -> Result<Names, BuildError> {
    if let Some(checkout) = Checkout::find(Path::new(flake_ref)) {
        return names_here(&checkout, flake_ref);
    }
    let (flake, system) = (Pinned::find(flake_ref)?, installable::system());
    let v = cached(&Kept::new(&flake, &format!("names{FORMAT}")), || {
        eprintln!("rhizo: listing what {flake_ref} has (once for each version)");
        Ok(shorten(crate::index::ask(&flake, &system, Ask::Apply(&names_of()))?))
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
    let list = names_of();
    let mut v = cached(&Kept::here(checkout, &flake, &format!("names{FORMAT}"), matters), || {
        eprintln!("rhizo: listing what {flake_ref} has (again after changes outside of pkgs/by-name)");
        let all = format!("pkgs: ({list}) (removeAttrs pkgs [ {quoted} ])");
        let mut v = shorten(crate::index::ask(&flake, &system, Ask::Apply(&all))?);
        // This is kept, and they may have changed again when it is used.
        set_packages(&mut v, &changed, |_| Some(Json::String("any".into())));
        Ok(v)
    })?;
    if !changed.is_empty() {
        let some = format!(
            "pkgs: ({list}) (builtins.intersectAttrs (pkgs.lib.genAttrs [ {quoted} ] (_: null)) pkgs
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
    let nested = get("nested").as_object().into_iter().flatten();
    let nested = nested.map(|(name, v)| (name.clone(), shape(v))).collect();
    Names { pkgs, nested, lib, stdenv, common: strings(get("common")), options: Some(options) }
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

/// Where nixpkgs keeps the packages of a set, and the type of their files. Also
/// where it keeps some that only need nixpkgs itself.
const HOMES: [(&str, &str); 29] = [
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
    ("home-assistant/custom-components", "HomeAssistantPackage"),
    ("netbox/plugins", "NetboxPackage"),
    ("octodns/providers", "PythonPackage"),
    ("pretix/plugins", "PretixPackage"),
    ("elisp-packages/manual-packages", "EmacsPackage"),
    ("package-management/nix/modular", "NixComponent"),
    ("bsd/freebsd/pkgs", "FreebsdPackage"),
    ("bsd/netbsd/pkgs", "NetbsdPackage"),
    ("bsd/openbsd/pkgs", "OpenbsdPackage"),
    ("cuda-modules/packages", "CudaPackage"),
    ("setup-hooks/arrayUtilities", "ArrayUtility"),
    ("frigate/models", "Package"),
    ("home-assistant/custom-lovelace-modules", "Package"),
    ("home-assistant/themes", "Package"),
    ("navidrome/plugins", "Package"),
    ("nginx/modules", "Package"),
    ("nushell/plugins", "Package"),
    ("obs-studio-plugin-set/plugins", "Package"),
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

/// What nixpkgs lists as modules of NixOS in `nixos/modules`: files, or
/// directories with a `default.nix`. The other files there are parts of modules,
/// or only used by some configurations.
pub fn module_list(dir: &Path) -> Option<Vec<String>> {
    let list = fs::read_to_string(dir.join("module-list.nix")).ok()?;
    Some(list.lines().filter_map(|l| l.trim().strip_prefix("./")).map(str::to_owned).collect())
}

/// Whether this file is one of those.
fn is_listed(file: &Path) -> bool {
    let list = |dir: &Path| {
        let file = file.strip_prefix(dir).ok()?.to_str()?;
        let names = [Some(file), file.strip_suffix("/default.nix")];
        Some(module_list(dir)?.iter().any(|l| names.contains(&Some(l))))
    };
    let modules = file.ancestors().find(|d| d.ends_with("nixos/modules"));
    modules.and_then(list).unwrap_or(false)
}

/// The type of a `package.nix` in `dir`. Elsewhere than in `pkgs/by-name`,
/// nixpkgs often calls them with the `callPackage` of some set, or with
/// arguments of their own.
fn package_in(dir: &Path) -> &'static str {
    // `by-name/he/hello`
    if dir.ancestors().nth(2).is_some_and(|d| d.ends_with("pkgs/by-name")) {
        return "Package";
    }
    let known = dir.ancestors().find_map(home);
    let elsewhere = || dir.ancestors().any(|d| d.ends_with("by-name") || checkout::is_nixpkgs(d));
    known.unwrap_or_else(|| if elsewhere() { "ScopePackage" } else { "Package" })
}

fn home(dir: &Path) -> Option<&'static str> {
    HOMES.iter().find(|(home, _)| dir.ends_with(home)).map(|(_, ty)| *ty)
}

/// The type that a file should have, going by its name, if it doesn't say.
pub fn usual(file: &Path, parsed: &rhizo_nix::File) -> Option<&'static str> {
    // Also when it is given as `package.nix`, the directories matter.
    let file = &std::path::absolute(file).ok()?;
    // Files that aren't packages often take other arguments, such as `lib: …`.
    let takes_a_set = matches!(&parsed.root.kind, Kind::Lambda(l) if l.formals.is_some());
    if matches!(parsed.root.kind, Kind::Typed(..)) {
        return None;
    }
    let (name, dir) = (file.file_name()?, file.parent()?);
    if name == "flake.nix" {
        return Some("Flake");
    }
    match name.to_str()? {
        "package.nix" => Some(package_in(dir)),
        // `pkgs/kde/gear/kate/default.nix`
        "default.nix" if dir.ancestors().nth(2)?.ends_with("pkgs/kde") => Some("KdePackage"),
        "hardware-configuration.nix" => Some("NixosModule"),
        // nix-darwin has this too, but no file for the hardware.
        "configuration.nix" if dir.join("hardware-configuration.nix").exists() => Some("NixosModule"),
        _ if takes_a_set && is_test(&parsed.root) => Some("Any -> NixosTest"),
        _ if is_listed(file) => Some("NixpkgsModule"),
        "default.nix" => home(dir.parent()?),
        _ if takes_a_set => home(dir),
        _ => None,
    }
}

/// What the callers of a file give it by name, as `version` in `callPackage
/// ./package.nix { version = "1"; }`. Looks in the `default.nix` and `flake.nix`
/// next to it and further up in its repository.
fn given(file: &Path) -> BTreeSet<Name> {
    fn search(e: &Expr, is_it: &dyn Fn(&str) -> bool, found: &mut BTreeSet<Name>) {
        if let Kind::Call(_, args) = &e.kind {
            for pair in args.windows(2) {
                if let (Kind::Path(path), Kind::Attrs(set)) = (&pair[0].kind, &pair[1].kind)
                    && is_it(path)
                {
                    found.extend(set.attrs.keys().cloned());
                }
            }
        }
        e.children().into_iter().for_each(|e| search(e, is_it, found));
    }
    let mut found = BTreeSet::new();
    let Ok(file) = file.canonicalize() else { return found };
    for dir in file.ancestors().skip(1) {
        for caller in ["default.nix", "flake.nix"] {
            let parsed = fs::read_to_string(dir.join(caller)).ok().and_then(|s| rhizo_nix::parse(&s).ok());
            if let Some(parsed) = parsed {
                let is_it = |path: &str| dir.join(path).canonicalize().is_ok_and(|p| p == file);
                search(&parsed.root, &is_it, &mut found);
            }
        }
        if dir.join("flake.nix").exists() || dir.join(".git").exists() {
            break;
        }
    }
    found
}

/// The errors and hints for a file at `path`.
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
            let unknown = |d: &Diagnostic| d.code == "type.no-package";
            if expected.is_none() && ty.is_some() && !path.ends_with("package.nix") {
                // The caller of these gives many of them names of its own.
                found.retain(|d| !unknown(d));
            } else if expected.is_none() && found.iter().any(unknown) {
                let given = given(path);
                found.retain(|d| !unknown(d) || !given.contains(&src[d.start as usize..d.end as usize]));
                // Callers further away may give more, but not in `pkgs/by-name`.
                let listed = path.ancestors().nth(3).is_some_and(|d| d.ends_with("pkgs/by-name"));
                found.iter_mut().filter(|d| unknown(d)).for_each(|d| d.hint = !listed);
            }
            Ok(found)
        }
        Err(e) => {
            let (start, end) = (e.span.start, e.span.end);
            Ok(vec![Diagnostic { start, end, code: "syntax", message: e.message, fix: None, hint: false }])
        }
    }
}

/// What is printed for one file, and how many errors and hints it has, and how
/// many were fixed.
fn check_file(
    file: &str,
    session: &Session,
    expected: Option<&str>,
    json: bool,
    fix: bool,
) -> Result<(String, [usize; 3]), String> {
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
    let hints = found.iter().filter(|d| d.hint).count();
    Ok((out, [found.len() - hints, hints, fixed]))
}

fn show(file: &str, src: &str, found: &[Diagnostic], json: bool, fixed: bool) -> String {
    let mut out = String::new();
    for d in found {
        let ((line, column), (end_line, end_column)) = (position(src, d.start), position(src, d.end));
        if json {
            out += &format!(
                r#"{{"file":{},"line":{line},"column":{column},"endLine":{end_line},"endColumn":{end_column},"severity":"{}","code":"{}","message":{}"#,
                json_str(file),
                if d.hint { "hint" } else { "error" },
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
            let how = match (fixed, d.hint) {
                (true, _) => "fixed: ",
                (_, true) => "hint: ",
                _ => "",
            };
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
    let results = threads::each(&files, BTreeMap::new, |sessions, (file, nixpkgs)| {
        let new = || Session::new(Prelude::new(Some(&known[nixpkgs])));
        check_file(file, sessions.entry(nixpkgs.clone()).or_insert_with(new), expected, json, fix)
    })?;
    let (mut errors, mut hints, mut fixed) = (0, 0, 0);
    for result in results {
        let (text, [wrong, unsure, done]) = result?;
        out!("{text}");
        errors += wrong;
        hints += unsure;
        fixed += done;
    }
    let files = o.args.len();
    if json {
        outln!(r#"{{"summary":{{"files":{files},"errors":{errors},"hints":{hints},"fixed":{fixed}}}}}"#);
    } else if fix {
        outln!("{files} files, {fixed} fixed, {errors} errors and {hints} hints left");
    } else {
        outln!("{files} files, {errors} errors, {hints} hints");
    }
    Ok(ExitCode::from(if errors == 0 { 0 } else { 1 }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// In a nixpkgs, names that a `package.nix` elsewhere asks for may be of a
    /// set that isn't known, unless its caller gives them.
    #[test]
    fn who_calls_a_file() {
        let dir = std::env::temp_dir().join(format!("rhizo-callers-{}", std::process::id()));
        let write = |name: &str, text: &str| {
            fs::create_dir_all(dir.join(name).parent().unwrap()).unwrap();
            fs::write(dir.join(name), text).unwrap();
            dir.join(name)
        };
        let src = "{ lib, version, tool, tol }: lib";
        let file = write("pkgs/foo/bar/package.nix", src);
        write(
            "pkgs/foo/default.nix",
            "{ self }: { bar = self.callPackage ./bar/package.nix { tool = 1; }; }",
        );
        write("pkgs/foo/bar/default.nix", "{ callPackage }: callPackage ./package.nix { version = \"1\"; }");
        write("flake.nix", "{ outputs = _: { }; }");
        let any = || Shape::Kind("any".to_owned());
        let pkgs = Shape::Set([("lib".to_owned(), any())].into());
        let (nested, common) = (BTreeMap::new(), Vec::new());
        let names = Names { pkgs, nested, lib: any(), stdenv: any(), common, options: None };
        let session = Session::new(Prelude::new(Some(&names)));
        let missing = |ty| {
            let found = find(src, &file, &session, ty).unwrap();
            found.iter().map(|d| &src[d.start as usize..d.end as usize]).collect::<Vec<_>>()
        };
        assert_eq!(missing(None), ["tol"]);
        assert_eq!(missing(Some("Package")), ["version", "tool", "tol"]);
        // Now it is nixpkgs.
        write("pkgs/top-level/all-packages.nix", "");
        write(".git", "");
        assert_eq!(missing(None), [""; 0]);
        fs::remove_dir_all(&dir).unwrap();
    }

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
        // Files that nixpkgs doesn't call with plain `callPackage`, or not only.
        for (file, ty) in [
            ("pkgs/servers/home-assistant/custom-components/foo/package.nix", "HomeAssistantPackage"),
            ("pkgs/servers/home-assistant/custom-lovelace-modules/foo/package.nix", "Package"),
            ("pkgs/os-specific/bsd/netbsd/pkgs/install/package.nix", "NetbsdPackage"),
            ("pkgs/os-specific/bsd/netbsd/pkgs/csu.nix", "NetbsdPackage"),
            ("pkgs/tools/package-management/nix/modular/src/libutil/package.nix", "NixComponent"),
            ("pkgs/development/python-modules/foo/package.nix", "PythonPackage"),
            ("pkgs/by-name/ne/netbox/package.nix", "Package"),
            ("pkgs/by-name/ne/netbox/plugins/netbox-dns/package.nix", "NetboxPackage"),
            ("pkgs/by-name/pa/packer/plugins/foo/package.nix", "ScopePackage"),
            ("pkgs/foo/package.nix", "Package"),
        ] {
            assert_eq!(usual(Path::new(file), &package), Some(ty), "{file}");
        }
        // Each of the types is one.
        let session = Session::new(Prelude::new(None));
        for (_, ty) in HOMES {
            session.check(&package, "{ lib }: lib", None, Some(ty)).unwrap();
        }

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
