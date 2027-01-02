//! Differential tests of the evaluator against `nix-instantiate`. They skip
//! (and say so) when `nix` is not on `PATH`.
//!
//! `RHIZO_PARITY_NIXPKGS=0` skips the one that evaluates nixpkgs. That one
//! takes a sample; `cargo test --release -- --ignored` compares every
//! top-level package.

use rhizo_eval::{Options, run};
use rhizo_nix::Span;
use rhizo_nix::types::{Type, parse_comment};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::Command;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

fn have_nix() -> bool {
    let ok = Command::new("nix").arg("--version").output().is_ok_and(|o| o.status.success());
    if !ok {
        eprintln!("skipping: nix not found");
    }
    ok
}

/// Everything is evaluated, and printed as Nix does.
fn ours(expr: &str, dir: &str) -> Result<String, String> {
    run(Options { nix_path: Vec::new(), ..Options::default() }, |eval| {
        let v = eval.eval_str(expr, dir).and_then(|v| eval.force_deep(&v));
        v.map(|v| eval.show(&v)).map_err(|e| eval.explain(&e))
    })
}

fn theirs(expr: &str, dir: &Path) -> Result<String, String> {
    let mut nix = Command::new("nix-instantiate");
    nix.args(["--eval", "--strict", "-E", expr]).env("NIX_PATH", "").current_dir(dir);
    let out = nix.output().unwrap();
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).into_owned());
    }
    Ok(String::from_utf8(out.stdout).unwrap().trim_end_matches('\n').to_owned())
}

/// Runs `f` on each of the items, on `threads` threads.
fn each<T: Sync>(items: &[T], threads: usize, f: impl Fn(&T) + Sync) {
    let next = AtomicUsize::new(0);
    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| {
                while let Some(item) = items.get(next.fetch_add(1, Ordering::Relaxed)) {
                    f(item);
                }
            });
        }
    });
}

#[test]
fn expressions_as_in_nix() {
    if !have_nix() {
        return;
    }
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let cases: Vec<_> = include_str!("cases.txt").lines().collect();
    let bad = Mutex::new(Vec::new());
    each(&cases, std::thread::available_parallelism().map_or(4, |n| n.get()), |expr| {
        let (own, nix) = (ours(expr, dir.to_str().unwrap()), theirs(expr, &dir));
        let same = match (&own, &nix) {
            (Ok(a), Ok(b)) => a == b,
            (a, b) => a.is_err() == b.is_err(),
        };
        if !same {
            bad.lock().unwrap().push(format!("{expr}\n  rhizo: {own:?}\n  nix:   {nix:?}"));
        }
    });
    let bad = bad.into_inner().unwrap();
    assert!(bad.is_empty(), "{} of {} differ:\n{}", bad.len(), cases.len(), bad.join("\n"));
}

/// Each name with the path of its derivation, or `false` if nixpkgs refuses
/// it (as broken, say), or `null` if it isn't a package.
fn packages(nixpkgs: &str, which: &str) -> String {
    format!(
        "let
          pkgs = import {nixpkgs} {{ config.allowAliases = false; overlays = [ ]; }};
          names = builtins.attrNames pkgs;
          path = p: if p.type or null == \"derivation\" then builtins.unsafeDiscardStringContext p.drvPath else null;
        in
        map (name: [ name (builtins.tryEval (path pkgs.${{name}})).value ]) ({which})"
    )
}

/// Compares lists that `packages` gives for some ranges of names.
fn compare(nixpkgs: &str, whiches: &[String], threads: usize) {
    let (bad, total) = (Mutex::new(Vec::new()), AtomicUsize::new(0));
    each(whiches, threads, |which| {
        let expr = packages(nixpkgs, which);
        let dir = Path::new("/");
        let (own, nix) = std::thread::scope(|s| {
            let nix = s.spawn(|| theirs(&expr, dir));
            (ours(&expr, "/"), nix.join().unwrap())
        });
        let (own, nix) = (own.unwrap(), nix.unwrap());
        let (own, nix): (Vec<_>, Vec<_>) = (own.split(" ] [ ").collect(), nix.split(" ] [ ").collect());
        assert_eq!(own.len(), nix.len());
        total.fetch_add(nix.len(), Ordering::Relaxed);
        let differ = own.iter().zip(&nix).filter(|(a, b)| a != b);
        bad.lock().unwrap().extend(differ.map(|(a, b)| format!("{a}, but in Nix {b}")));
    });
    let (bad, total) = (bad.into_inner().unwrap(), total.into_inner());
    assert!(bad.is_empty(), "{} of {total} packages differ:\n{}", bad.len(), bad.join("\n"));
    eprintln!("{total} packages have the same derivations");
}

fn nixpkgs() -> String {
    let out = Command::new("nix").args(["eval", "--raw", "nixpkgs#path"]).output().unwrap();
    assert!(out.status.success());
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn nixpkgs_as_in_nix() {
    if !have_nix() {
        return;
    }
    if std::env::var("RHIZO_PARITY_NIXPKGS").as_deref() == Ok("0") {
        return eprintln!("skipping: RHIZO_PARITY_NIXPKGS=0");
    }
    let sample = "builtins.genList (i: builtins.elemAt names (i * 200)) (builtins.length names / 200)
      ++ [ \"hello\" \"firefox\" \"ripgrep\" \"python3\" \"ghc\" \"rustc\" ]";
    compare(&nixpkgs(), &[sample.to_owned()], 1);
}

/// The measure of OBJECTIVES.md G1.
#[test]
#[ignore = "takes minutes"]
fn all_of_nixpkgs_as_in_nix() {
    if !have_nix() {
        return;
    }
    let part = |i| {
        format!(
            "let n = builtins.length names; from = {i} * 500; in
            if from >= n then [ ] else
            builtins.genList (i: builtins.elemAt names (from + i)) (if from + 500 > n then n - from else 500)"
        )
    };
    compare(&nixpkgs(), &(0..60).map(part).collect::<Vec<_>>(), 2);
}

/// A value of each kind, where `LIB` is a directory.
const VALUES: [(&str, &str); 10] = [
    ("Int", "1"),
    ("Float", "1.5"),
    ("Bool", "true"),
    ("Null", "null"),
    ("String", "\"a\""),
    ("Path", "LIB/default.nix"),
    ("Drv", r#"{ type = "derivation"; name = "n"; outPath = "/x"; drvPath = "/d"; meta = { }; }"#),
    ("List", "[ \"a\" ]"),
    ("Set", "{ k = \"a\"; }"),
    ("Fun", "(x: x)"),
];

fn takes(t: &Type, kind: &str) -> bool {
    match t {
        Type::Union(parts) => parts.iter().any(|t| takes(t, kind)),
        Type::Null | Type::Bool | Type::Int | Type::Path | Type::List(_) | Type::Fun(_) => {
            kind == value_of(t).0
        }
        Type::Float => ["Int", "Float"].contains(&kind),
        Type::Str | Type::Text(_) => kind == "String",
        Type::Record(_) => ["Set", "Drv"].contains(&kind),
        Type::Named(n) if &**n == "Drv" => kind == "Drv",
        _ => true,
    }
}

/// The name of a type's kind, and a value of that type.
fn value_of(t: &Type) -> (&'static str, String) {
    let kind = match t {
        Type::Union(parts) => return value_of(&parts[0]),
        Type::List(t) => return ("List", format!("[ {} ]", value_of(t).1)),
        // Each variable has another value, so that mixing them up is noticed.
        Type::Var(v) => return ("String", format!("{:?}", &**v)),
        Type::Fun(f) => return ("Fun", format!("(x: builtins.deepSeq x {})", value_of(&f.1).1)),
        Type::Record(r) => {
            let fields = r.fields.iter().filter(|(_, f)| !f.optional);
            let fields = fields.map(|(n, f)| format!("{n} = {}; ", value_of(&f.ty).1)).collect::<String>();
            let rest = r.rest.as_ref().map(|t| format!("k = {}; ", value_of(t).1)).unwrap_or_default();
            return ("Set", format!("{{ {fields}{rest}}}"));
        }
        Type::Null => "Null",
        Type::Bool => "Bool",
        Type::Int => "Int",
        Type::Float => "Float",
        Type::Path => "Path",
        Type::Named(n) if &**n == "Drv" => "Drv",
        _ => "String",
    };
    (kind, VALUES.iter().find(|(k, _)| *k == kind).unwrap().1.to_owned())
}

/// Arguments for functions that refuse those that `value_of` makes.
const ARGUMENTS: [(&str, &[&str]); 20] = [
    ("builtins.appendContext", &["\"a\"", "{ }"]),
    (
        "builtins.convertHash",
        &[r#"{ hash = "sha256-47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU="; toHashFormat = "base16"; }"#],
    ),
    ("builtins.flakeRefToString", &[r#"{ type = "github"; owner = "a"; repo = "b"; }"#]),
    ("builtins.fromTOML", &["\"a = 1\""]),
    ("builtins.genericClosure", &["{ startSet = [ { key = 1; } ]; operator = x: [ ]; }"]),
    ("builtins.hashFile", &["\"sha256\"", "LIB/default.nix"]),
    ("builtins.hashString", &["\"sha256\"", "\"a\""]),
    ("builtins.path", &["{ path = LIB/default.nix; }"]),
    ("builtins.readDir", &["LIB"]),
    ("lib.cartesianProduct", &["{ k = [ \"a\" ]; }"]),
    ("lib.concatAttrValues", &["{ k = [ \"a\" ]; }"]),
    ("lib.genAttrs'", &["[ \"a\" ]", "(x: { name = x; value = \"b\"; })"]),
    ("lib.getExe", &[r#"{ type = "derivation"; name = "n"; outPath = "/x"; meta.mainProgram = "n"; }"#]),
    ("lib.showOptionWithDefLocs", &["{ loc = [ \"a\" ]; files = [ \"f\" ]; }"]),
    ("lib.splitByAndCompare", &["(x: true)", "(x: y: 1)", "(x: y: 1)", "\"a\"", "\"a\""]),
    ("lib.trimWith", &["{ start = true; end = true; }", "\" a \""]),
    ("lib.updateManyAttrsByPath", &["[ { path = [ \"k\" ]; update = x: x; } ]", "{ k = 1; }"]),
    ("lib.versions.minor", &["\"1.2.3\""]),
    ("lib.versions.patch", &["\"1.2.3\""]),
    ("builtins.findFile", &["[ { prefix = \"a\"; path = LIB; } ]", "\"a/default.nix\""]),
];

fn arguments(name: &str, params: &[Type]) -> Vec<String> {
    match ARGUMENTS.iter().find(|(n, _)| *n == name) {
        Some((_, args)) => args.iter().map(|a| a.to_string()).collect(),
        None => params.iter().map(|p| value_of(p).1).collect(),
    }
}

/// The functions of `lib` and the builtins in `nixpkgs.types`, by name.
fn typed_functions() -> Vec<(&'static str, Type)> {
    let lines = include_str!("../../rhizo-nix/src/nixpkgs.types").lines();
    let typed = lines.filter_map(|line| line.split_once(" : ")).filter(|(name, ty)| {
        (name.starts_with("lib.") || name.starts_with("builtins.")) && !ty.ends_with(',')
    });
    typed.map(|(name, ty)| (name, parse(ty).unwrap_or_else(|| panic!("{name} has no type")))).collect()
}

fn parse(ty: &str) -> Option<Type> {
    parse_comment(ty, Span::new(0, ty.len())).ok()?.ty
}

/// The types of a function's arguments, and of its result.
fn params(ty: &Type) -> (Vec<Type>, Type) {
    let (mut params, mut ty) = (Vec::new(), ty.clone());
    while let Type::Fun(f) = &ty {
        params.push(f.0.clone());
        ty = f.1.clone();
    }
    (params, ty)
}

/// What `rhizo check` calls an error has to be one. So the functions of `lib`
/// and the builtins are given arguments that their types don't allow.
#[test]
fn functions_refuse_what_their_types_do() {
    if !have_nix() {
        return;
    }
    if std::env::var("RHIZO_PARITY_NIXPKGS").as_deref() == Ok("0") {
        return eprintln!("skipping: RHIZO_PARITY_NIXPKGS=0");
    }
    let lib = nixpkgs() + "/lib";

    let mut calls: Vec<(String, Vec<(String, String)>)> = Vec::new();
    for (name, ty) in typed_functions() {
        let (params, _) = params(&ty);
        let good = arguments(name, &params);
        let call = |args: &[String]| format!("{name} {}", args.join(" ")).replace("LIB", &lib);
        let mut wrong = Vec::new();
        for (i, param) in params.iter().enumerate() {
            let mut with = |kind: String, value: String| {
                let mut args = good.clone();
                args[i] = value;
                wrong.push((format!("{name}, argument {}: {kind}", i + 1), call(&args)));
            };
            for (kind, value) in VALUES {
                if !takes(param, kind) {
                    with(kind.to_owned(), value.to_owned());
                }
                if let Type::List(t) = param
                    && !takes(t, kind)
                {
                    with(format!("[{kind}]"), format!("[ {value} ]"));
                }
            }
        }
        calls.push((call(&good), wrong));
    }

    let (tried, accepted) = run(Options::default(), |eval| {
        let works = |call: &str| {
            let v = eval.eval_str(&format!("let lib = import {lib}; in {call}"), "/");
            v.and_then(|v| eval.force_deep(&v)).is_ok()
        };
        // If a call fails anyway, it says nothing.
        let wrong: Vec<_> = calls.iter().filter(|(good, _)| works(good)).flat_map(|(_, w)| w).collect();
        let accepted = wrong.iter().filter(|(_, call)| works(call)).map(|(what, _)| what.clone());
        (wrong.len(), accepted.collect::<Vec<_>>())
    });
    // For these, `check` only gives hints (`passes` in check.rs).
    let hints = [
        "lib.optionals, argument 2",
        "lib.optionalString, argument 2",
        "lib.splitString, argument 1",
        "lib.nameValuePair, argument 1",
        "builtins.addErrorContext, argument 1",
    ];
    let wrong: Vec<_> = accepted.iter().filter(|what| !hints.iter().any(|h| what.starts_with(h))).collect();
    assert!(wrong.is_empty(), "these work: {wrong:#?}");
    assert!(tried > 2000, "only {tried} were tried");
}

/// An expression for whether `v` has the type. `vars` says whether type
/// variables stand for what `value_of` gives them, or for anything.
fn has_type(t: &Type, v: &str, vars: bool, depth: usize) -> String {
    let inner = |t: &Type, v: &str| has_type(t, v, vars, depth + 1);
    let x = format!("x{depth}");
    match t {
        Type::Never => format!("builtins.seq {v} false"),
        Type::Null => format!("{v} == null"),
        Type::Bool => format!("builtins.isBool {v}"),
        Type::Int => format!("builtins.isInt {v}"),
        Type::Float => format!("(builtins.isInt {v} || builtins.isFloat {v})"),
        Type::Str => format!("builtins.isString {v}"),
        Type::Path => format!("builtins.isPath {v}"),
        Type::Text(s) => format!("{v} == {s:?}"),
        Type::Fun(_) => format!("builtins.isFunction {v}"),
        Type::List(t) => format!("(builtins.isList {v} && builtins.all ({x}: {}) {v})", inner(t, &x)),
        Type::Union(parts) => {
            format!("({})", parts.iter().map(|t| inner(t, v)).collect::<Vec<_>>().join(" || "))
        }
        Type::Record(r) => {
            let mut all = vec![format!("builtins.isAttrs {v}")];
            for (name, f) in &r.fields {
                let has = format!("{v} ? {name:?}");
                let fits = inner(&f.ty, &format!("{v}.{name:?}"));
                all.push(match f.optional {
                    true => format!("(!({has}) || {fits})"),
                    false => format!("{has} && {fits}"),
                });
            }
            let names = r.fields.keys().map(|n| format!("{n:?} ")).collect::<String>();
            let rest = format!("(removeAttrs {v} [ {names}])");
            all.push(match &r.rest {
                Some(t) => format!("builtins.all ({x}: {}) (builtins.attrValues {rest})", inner(t, &x)),
                None => format!("{rest} == {{ }}"),
            });
            format!("({})", all.join(" && "))
        }
        Type::Named(n) if &**n == "Drv" => format!("(({v}).type or null) == \"derivation\""),
        Type::Var(_) if vars => format!("{v} == {}", value_of(t).1),
        _ => "true".into(),
    }
}

/// The types say what a function gives, too. So the functions of `lib` and the
/// builtins are called with all kinds of arguments that their types allow.
#[test]
fn functions_give_what_their_types_say() {
    if !have_nix() {
        return;
    }
    if std::env::var("RHIZO_PARITY_NIXPKGS").as_deref() == Ok("0") {
        return eprintln!("skipping: RHIZO_PARITY_NIXPKGS=0");
    }
    let lib = nixpkgs() + "/lib";

    let mut calls = Vec::new();
    for (name, ty) in typed_functions() {
        let (params, result) = params(&ty);
        let good = arguments(name, &params);
        let mut add = |args: &[String], vars| {
            let call = format!("{name} {}", args.join(" "));
            let check = format!("let lib = import LIB; v = {call}; in {}", has_type(&result, "v", vars, 0));
            calls.push((call, check.replace("LIB", &lib)));
        };
        add(&good, true);
        for (i, param) in params.iter().enumerate() {
            for (kind, value) in VALUES {
                let mut args = good.clone();
                if takes(param, kind) {
                    args[i] = value.to_owned();
                    add(&args, false);
                }
            }
        }
    }
    let (tried, wrong) = run(Options::default(), |eval| {
        let results = calls.iter().filter_map(|(call, check)| {
            // If a call fails, it gives nothing.
            let v = eval.eval_str(check, "/").ok()?;
            Some((call, eval.show(&v) == "true"))
        });
        let results: Vec<_> = results.collect();
        let name = |call: &str| call.split(' ').next().unwrap().to_owned();
        let worked: BTreeSet<_> = results.iter().map(|(call, _)| name(call)).collect();
        let untried: BTreeSet<_> = calls.iter().map(|(call, _)| name(call)).collect();
        let untried: Vec<_> = untried.difference(&worked).cloned().collect();
        // The rest need the network, or always fail.
        assert!(
            !untried.iter().any(|n| n.starts_with("lib.")),
            "no call works of {untried:?}: see ARGUMENTS"
        );
        let wrong = results.iter().filter(|(_, fits)| !fits).map(|(call, _)| (*call).clone());
        (results.len(), wrong.collect::<Vec<_>>())
    });
    // These give back what isn't a string or a set as it is. Few use them so,
    // and the results that their types name are worth more.
    let known = ["lib.optionalString ", "lib.removePrefix ", "lib.removeSuffix ", "lib.mergeAttrsList "];
    let wrong: Vec<_> = wrong.iter().filter(|call| !known.iter().any(|k| call.starts_with(k))).collect();
    assert!(wrong.is_empty(), "these give something else: {wrong:#?}");
    eprintln!("{tried} of {} calls work, and give what the types say", calls.len());
    assert!(tried > 500, "only {tried} worked");
}

/// The type that the documentation of a function in `lib` gives, in our syntax.
fn documented(comment: &str) -> Option<String> {
    let (_, block) = comment.split_once("# Type")?;
    let text = block.split("```").nth(1)?;
    let (_, ty) = text.split_once('\n')?.1.split_once(':')?;
    let ty = ty.trim_start_matches(':').replace("[String] ::", "... :").replace("::", ":").replace(';', ",");
    let mut out = String::new();
    for word in ty.split_inclusive(|c: char| !c.is_ascii_alphanumeric()) {
        let name = word.trim_end_matches(|c: char| !c.is_ascii_alphanumeric());
        out.push_str(match name {
            "AttrSet" | "Attrs" => "{ ... }",
            "Derivation" | "Package" => "Drv",
            "Number" => "(Int | Float)",
            "StorePath" => "String",
            "bool" => "Bool",
            "int" => "Int",
            "string" => "String",
            name => name,
        });
        out.push_str(&word[name.len()..]);
    }
    Some(out)
}

/// The documented types of `lib`, by the file and the name of the function.
fn documentation(lib: &str) -> BTreeMap<(String, String), String> {
    let mut out = BTreeMap::new();
    for entry in std::fs::read_dir(lib).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|e| e != "nix") {
            continue;
        }
        // `lib.fixedPoints` is in `fixed-points.nix`.
        let file = path.file_stem().unwrap().to_str().unwrap().replace('-', "");
        let src = std::fs::read_to_string(&path).unwrap();
        for part in src.split("/**").skip(1) {
            let Some((comment, code)) = part.split_once("*/") else { continue };
            // `inherit (builtins) name;` and comments can come before the name.
            let mut lines = code.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#'));
            let Some(line) = lines.next() else { continue };
            let line = match line.strip_prefix("inherit") {
                Some(rest) => rest.rsplit(')').next().unwrap().trim(),
                None => line,
            };
            let line = if line.is_empty() { lines.next().unwrap_or_default() } else { line };
            let name = line.split([' ', ';', '=']).next().unwrap();
            if let Some(ty) = documented(comment) {
                out.insert((file.clone(), name.to_owned()), ty);
            }
        }
    }
    out
}

/// Type variables of ours start with this, so that they differ from those of
/// the documentation.
const OURS: &str = "our ";

/// Whether all of `a` is in `b`. Our type variables stand for what they meet
/// first, and our `Any` for everything.
fn within(a: &Type, b: &Type, vars: &mut BTreeMap<String, Type>) -> bool {
    for (t, other) in [(a, b), (b, a)] {
        let Type::Var(v) = t else { continue };
        let Some(v) = v.strip_prefix(OURS) else { continue };
        return match vars.get(v).cloned() {
            _ if v == "Any" => true,
            Some(bound) => within(other, &bound, vars) || within(&bound, other, vars),
            None => {
                vars.insert(v.to_owned(), other.clone());
                true
            }
        };
    }
    match (a, b) {
        (_, Type::Any) | (Type::Never, _) => true,
        (Type::Union(parts), _) => parts.iter().all(|a| within(a, b, vars)),
        (_, Type::Union(parts)) => {
            // A variable would take anything, so it comes last.
            let (last, first): (Vec<_>, Vec<_>) = parts.iter().partition(|t| matches!(t, Type::Var(_)));
            first.into_iter().chain(last).any(|b| {
                let mut tried = vars.clone();
                let fits = within(a, b, &mut tried);
                if fits {
                    *vars = tried;
                }
                fits
            })
        }
        (Type::List(a), Type::List(b)) => within(a, b, vars),
        (Type::Fun(a), Type::Fun(b)) => within(&b.0, &a.0, vars) && within(&a.1, &b.1, vars),
        (Type::Int, Type::Float) | (Type::Text(_), Type::Str) => true,
        (Type::Named(n), Type::Record(_)) => &**n == "Drv",
        (Type::Record(a), Type::Record(b)) => {
            b.fields.iter().all(|(name, f)| match (a.fields.get(name), &a.rest) {
                (Some(own), _) => within(&own.ty, &f.ty, vars),
                (None, rest) => f.optional || rest.is_some(),
            }) && a
                .fields
                .iter()
                .filter(|(name, _)| !b.fields.contains_key(*name))
                .all(|(_, f)| b.rest.as_ref().is_some_and(|rest| within(&f.ty, rest, vars)))
                && match (&a.rest, &b.rest) {
                    (Some(a), Some(b)) => within(a, b, vars),
                    _ => true,
                }
        }
        _ => a == b,
    }
}

/// Our types of `lib` have to take all arguments that its documentation allows,
/// and give results of the types that it names, unless Nix disagrees with it.
#[test]
fn types_of_lib_as_documented() {
    if !have_nix() {
        return;
    }
    if std::env::var("RHIZO_PARITY_NIXPKGS").as_deref() == Ok("0") {
        return eprintln!("skipping: RHIZO_PARITY_NIXPKGS=0");
    }
    let lib = nixpkgs() + "/lib";
    let docs = documentation(&lib);
    // `inherit (self.strings) concatStrings …;`
    let default = std::fs::read_to_string(format!("{lib}/default.nix")).unwrap();
    let mut files = BTreeMap::new();
    for part in default.split("inherit (self.").skip(1) {
        let (file, names) = part.split_once(')').unwrap();
        let names = names.split(';').next().unwrap().lines().map(|l| l.split('#').next().unwrap());
        files.extend(names.flat_map(str::split_whitespace).map(|name| (name, file)));
    }

    let (mut same, mut differ) = (0, Vec::new());
    for (name, ty) in typed_functions() {
        let Some(path) = name.strip_prefix("lib.") else { continue };
        let (file, short) = path.split_once('.').unwrap_or((files.get(path).unwrap_or(&""), path));
        let Some(text) = docs.get(&(file.to_lowercase(), short.to_owned())) else { continue };
        let Some(doc) = parse(text) else {
            differ.push(format!("{name}: can't read {text}"));
            continue;
        };
        let ours = ty.map(&mut |t| match t {
            Type::Var(v) => Some(Type::Var(format!("{OURS}{v}").into())),
            Type::Any => Some(Type::Var(format!("{OURS}Any").into())),
            _ => None,
        });
        if within(&ours, &doc, &mut BTreeMap::new()) {
            same += 1;
        } else {
            differ.push(format!("{name}: {ty}, documented as {}", text.trim()));
        }
    }
    assert!(differ.is_empty(), "these differ from the documentation: {differ:#?}");
    eprintln!("{same} types of lib agree with the documentation");
    assert!(same > 190, "only {same} were found");
}
