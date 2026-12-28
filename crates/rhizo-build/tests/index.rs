//! The output-path index compared with what `nix eval` says for the same
//! attributes. Tests skip (and say so) without `nix`;
//! `RHIZO_PARITY_NIXPKGS=0` skips the one that evaluates nixpkgs.

use std::fs;
use std::path::PathBuf;
use std::process::Command;

use rhizo_build::index::{self, Ask, Entry, Found, Index};
use rhizo_build::installable::{self, Pinned};
use rhizo_build::query;

fn have_nix() -> bool {
    let ok = Command::new("nix").arg("--version").output().is_ok_and(|o| o.status.success());
    if !ok {
        eprintln!("skipping: nix not found");
    }
    ok
}

/// `flake#attr.outPath` for each output, or `None` if Nix fails.
fn nix_out_path(flake: &str, attr: &str, output: &str) -> Option<String> {
    let inst = format!("{flake}#{attr}.{output}.outPath");
    let out = Command::new("nix").args(["eval", "--raw", "--read-only", &inst]).output().unwrap();
    out.status.success().then(|| String::from_utf8(out.stdout).unwrap())
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!("rhizo-index-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

const FLAKE: &str = r#"{
  outputs = _: let
    drv = name: extra: derivation ({ inherit name; system = "SYSTEM"; builder = "/bin/sh"; } // extra);
    legacy = {
      both = drv "from-legacy" { };
      multi = drv "multi" { outputs = [ "out" "dev" "man" ]; }
        // { meta.outputsToInstall = [ "out" "man" ]; };
      justDev = legacy.multi.dev // { outputSpecified = true; meta = legacy.multi.meta; };
      set = {
        recurseForDerivations = true;
        "a.b" = drv "dotted" { };
        "do$lar" = drv "dollar" { };
        nested = { recurseForDerivations = true; deep = drv "deep" { }; };
      };
      alias = {
        recurseForDerivations = false;
        aliased = drv "aliased" { };
        inner = { recurseForDerivations = false; unlisted = drv "unlisted" { }; };
      };
      copy = legacy // { recurseForDerivations = false; };
      hidden = { inside = drv "inside" { }; };
      refused = drv "refused" { } // { drvPath = throw "unfree"; };
      aborts = drv "aborts" { } // { drvPath = abort "no way"; };
      floating = drv "floating" { __contentAddressed = true; outputHashMode = "recursive"; outputHashAlgo = "sha256"; };
      removed = throw "removed";
      notAPackage = 1;
      lib = { f = x: x; };
    };
  in {
    packages.SYSTEM = {
      both = drv "from-packages" { };
      only = drv "only" { };
    };
    legacyPackages.SYSTEM = legacy;
  };
}"#;

#[test]
fn small_flake_matches_nix() {
    if !have_nix() {
        return;
    }
    let system = installable::system();
    let t = TempDir::new("small");
    // Apart, because whatever is in a `path:` flake's directory is part of it.
    let (src, dir) = (t.0.join("src"), t.0.join("cache"));
    fs::create_dir(&src).unwrap();
    fs::write(src.join("flake.nix"), FLAKE.replace("SYSTEM", &system)).unwrap();
    let flake_ref = format!("path:{}", src.display());
    let flake = Pinned::find(&flake_ref).unwrap();
    let worker = |ask: Ask| index::answer(&flake, &system, ask);
    let built = Index::build(&flake, &system, 2, &worker, |_| {}).unwrap();

    // It survives being saved.
    let file = index::file(&dir, &flake, &system);
    assert!(Index::load(&file).unwrap().is_none());
    built.save(&file).unwrap();
    let index = Index::load(&file).unwrap().unwrap();
    assert_eq!((&index.url, &index.system), (&flake.url(), &system));

    let attrs: Vec<String> = index.entries().map(|(a, _)| a.to_owned()).collect();
    let want = [
        "aborts",
        "alias.aliased",
        "both",
        "floating",
        "justDev",
        "multi",
        "only",
        "refused",
        "set.\"a.b\"",
        "set.do$lar",
        "set.nested.deep",
    ];
    assert_eq!(attrs, want);

    for (attr, entry) in index.entries() {
        match entry {
            Entry::Package { outputs, .. } => {
                for (o, p) in &outputs {
                    assert_eq!(nix_out_path(&flake_ref, attr, o), Some(p.to_string()), "{attr}^{o}");
                    assert!(index.providers(p).contains(&(attr, o.as_str())), "{p}");
                }
                // The same outputs as evaluating the installable gives.
                for suffix in ["", "^*"] {
                    let inst = format!("{flake_ref}#{attr}{suffix}");
                    let indexed = query::indexed_roots(&dir, &inst).expect("indexed");
                    assert_eq!(indexed, query::evaluated_roots(&inst).unwrap(), "{inst}");
                }
            }
            Entry::Refused => assert_eq!(attr, "refused"),
            Entry::Failed(why) if attr == "aborts" => assert!(why.contains("no way"), "{why}"),
            // Why depends on whether this Nix allows content addressing.
            Entry::Failed(why) => assert_eq!(attr, "floating", "{why}"),
        }
    }
    let Some(Entry::Package { install, .. }) = index.get(&["justDev".into()]) else { panic!("no justDev") };
    assert!(install.iter().eq(["dev"]), "{install:?}");
    let counts = index.counts();
    assert_eq!((counts.packages, counts.refused, counts.failed), (8, 1, 2));
    // What the index cannot answer is left to evaluation.
    for inst in ["#refused", "#aborts", "#hidden.inside", "#alias.inner.unlisted", "#multi^nope", "#nope", ""]
    {
        assert_eq!(query::indexed_roots(&dir, &format!("{flake_ref}{inst}")), None, "{inst}");
    }
}

#[test]
fn nixpkgs_sample_matches_nix() {
    if std::env::var("RHIZO_PARITY_NIXPKGS").as_deref() == Ok("0") {
        eprintln!("skipping: RHIZO_PARITY_NIXPKGS=0");
        return;
    }
    if !have_nix() {
        return;
    }
    let system = installable::system();
    let flake = match Pinned::find("nixpkgs") {
        Ok(f) => f,
        Err(e) => return eprintln!("skipping: cannot resolve nixpkgs: {e}"),
    };
    let names = ["hello", "git", "openssl", "python3Packages.numpy", "linuxPackages.kernel", "vscode"];
    let attrs: Vec<_> = names.iter().map(|n| index::parse_attr(n).unwrap()).collect();
    let entries = index::evaluate(&|ask: Ask| index::answer(&flake, &system, ask), &attrs).unwrap();
    let url = flake.url();
    std::thread::scope(|s| {
        for (attr, entry) in names.iter().zip(&entries) {
            let url = &url;
            s.spawn(move || match entry {
                Found::Package(Entry::Package { outputs, .. }, about) => {
                    assert!(!about.description.is_empty(), "{attr}");
                    for (o, p) in outputs {
                        assert_eq!(nix_out_path(url, attr, o), Some(p.to_string()), "{attr}^{o}");
                    }
                }
                other => {
                    let Found::Package(Entry::Refused, about) = other else { panic!("{attr}: {other:?}") };
                    assert_eq!((*attr, &*about.name, &*about.program), ("vscode", "vscode", "code"));
                    assert_eq!(nix_out_path(url, attr, "out"), None);
                }
            });
        }
    });
}
