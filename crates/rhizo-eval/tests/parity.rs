//! Differential tests of the evaluator against `nix-instantiate`. They skip
//! (and say so) when `nix` is not on `PATH`.
//!
//! `RHIZO_PARITY_NIXPKGS=0` skips the one that evaluates nixpkgs. That one
//! takes a sample; `cargo test --release -- --ignored` compares every
//! top-level package.

use rhizo_eval::{Options, run};
use rhizo_nix::Span;
use rhizo_nix::types::{Type, parse_comment};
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
    for line in include_str!("../../rhizo-nix/src/nixpkgs.types").lines() {
        let Some((name, ty)) = line.split_once(" : ") else { continue };
        if !(name.starts_with("lib.") || name.starts_with("builtins.")) || ty.ends_with(',') {
            continue;
        }
        let comment = parse_comment(ty, Span::new(0, ty.len())).unwrap();
        let mut ty = comment.ty.expect("it has a type");
        let mut params = Vec::new();
        while let Type::Fun(f) = &ty {
            params.push(f.0.clone());
            ty = f.1.clone();
        }
        let good: Vec<_> = params.iter().map(|p| value_of(p).1).collect();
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
