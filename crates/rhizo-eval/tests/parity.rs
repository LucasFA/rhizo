//! Differential tests of the evaluator against `nix-instantiate`. They skip
//! (and say so) when `nix` is not on `PATH`.
//!
//! `RHIZO_PARITY_NIXPKGS=0` skips the one that evaluates nixpkgs. That one
//! takes a sample; `cargo test --release -- --ignored` compares every
//! top-level package.

use rhizo_eval::{Options, run};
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
