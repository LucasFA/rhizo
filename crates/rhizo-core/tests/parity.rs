//! Differential tests against a real Nix. Each test skips (and says so) when
//! `nix` is not on `PATH`, so they also pass inside a build sandbox.
//!
//! `RHIZO_PARITY_NIXPKGS=0` skips the tests that evaluate nixpkgs.

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;

use rhizo_core::store::Checker;
use rhizo_core::{hash, nar, nixbase32, store_path};

fn nix(args: &[&str]) -> Option<Vec<u8>> {
    let out = Command::new(args[0]).args(&args[1..]).output().ok()?;
    if !out.status.success() {
        panic!("{args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
    }
    Some(out.stdout)
}

fn nix_str(args: &[&str]) -> Option<String> {
    nix(args).map(|o| String::from_utf8(o).unwrap().trim().to_owned())
}

fn have_nix() -> bool {
    let ok = Command::new("nix").arg("--version").output().is_ok_and(|o| o.status.success());
    if !ok {
        eprintln!("skipping: nix not found");
    }
    ok
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!("rhizo-test-{tag}-{}", std::process::id()));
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

/// A tree that exercises every NAR case: padding lengths, the executable
/// bit, symlinks (dangling too), empty files and directories, and names
/// whose byte order differs from a naive sort.
fn make_tree(root: &Path) {
    let w = |p: &str, data: &[u8]| fs::write(root.join(p), data).unwrap();
    fs::create_dir_all(root.join("sub/deeper")).unwrap();
    fs::create_dir_all(root.join("empty-dir")).unwrap();
    w("empty", b"");
    for n in 1..=9 {
        w(&format!("len{n}"), &vec![b'x'; n]);
    }
    w("sub/deeper/file", b"deep\n");
    w("B-upper", b"upper sorts before lower");
    w("a-lower", b"lower");
    w("run.sh", b"#!/bin/sh\necho hi\n");
    fs::set_permissions(root.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    symlink("sub/deeper/file", root.join("link")).unwrap();
    symlink("/does/not/exist", root.join("dangling")).unwrap();
}

#[test]
fn nar_dump_matches_nix_store_dump() {
    if !have_nix() {
        return;
    }
    let t = TempDir::new("nar");
    let root = t.0.join("tree");
    fs::create_dir(&root).unwrap();
    make_tree(&root);
    for p in [root.clone(), root.join("run.sh"), root.join("link"), root.join("empty")] {
        let want = nix(&["nix-store", "--dump", p.to_str().unwrap()]).unwrap();
        let mut got = Vec::new();
        nar::dump(&p, &mut got).unwrap();
        assert!(got == want, "NAR differs for {}", p.display());
    }
}

#[test]
fn added_source_path_matches() {
    if !have_nix() {
        return;
    }
    let t = TempDir::new("src");
    let root = t.0.join("my-source");
    fs::create_dir(&root).unwrap();
    make_tree(&root);
    let want = nix_str(&["nix-store", "--add", root.to_str().unwrap()]).unwrap();
    let (h, _) = nar::hash_path(&root).unwrap();
    let got = store_path::make_source("my-source", &h, []).unwrap();
    assert_eq!(got.to_string(), want);

    let narhash = nix_str(&["nix-hash", "--type", "sha256", "--base32", root.to_str().unwrap()]).unwrap();
    assert_eq!(nixbase32::encode(&h), narhash);
}

#[test]
fn text_paths_match() {
    if !have_nix() {
        return;
    }
    let want =
        nix_str(&["nix", "eval", "--raw", "--expr", r#"builtins.toFile "greeting" "hello\n""#]).unwrap();
    let got = store_path::make_text("greeting", &hash::sha256(b"hello\n"), []).unwrap();
    assert_eq!(got.to_string(), want);
}

/// Derivations without nixpkgs: input-addressed with several outputs, a
/// flat and a recursive fixed output, one that depends on both, and
/// strings that need escaping.
#[test]
fn handwritten_derivations_match() {
    if !have_nix() {
        return;
    }
    let expr = r#"
      let
        sys = builtins.currentSystem;
        flat = derivation {
          name = "fixed-flat"; system = sys; builder = "/bin/sh";
          outputHashMode = "flat"; outputHashAlgo = "sha256";
          outputHash = "0000000000000000000000000000000000000000000000000000";
        };
        rec' = derivation {
          name = "fixed-rec"; system = sys; builder = "/bin/sh";
          outputHashMode = "recursive"; outputHashAlgo = "sha256";
          outputHash = "1111111111111111111111111111111111111111111111111111";
        };
        sha1 = derivation {
          name = "fixed-sha1"; system = sys; builder = "/bin/sh";
          outputHashMode = "recursive"; outputHashAlgo = "sha1";
          outputHash = "0000000000000000000000000000000000000000";
        };
      in derivation {
        name = "top"; system = sys; builder = "/bin/sh";
        outputs = [ "out" "dev" "lib" ];
        args = [ "-c" "echo \"quoted\" \\ back\nslash\ttab\r" ];
        deps = [ flat rec' sha1 ];
        src = builtins.toFile "src.txt" "source";
      }
    "#;
    let drv = nix_str(&["nix-instantiate", "--expr", expr]).unwrap();
    let results = Checker::default().check_closure(&drv);
    assert_eq!(results.len(), 4);
    for (path, r) in results {
        let c = r.unwrap_or_else(|e| panic!("{path}: {e}"));
        assert!(c.ok(), "{c:#?}");
    }
}

#[test]
fn nixpkgs_hello_closure_matches() {
    if !have_nix() || std::env::var("RHIZO_PARITY_NIXPKGS").as_deref() == Ok("0") {
        return;
    }
    let drv = nix_str(&["nix", "eval", "--raw", "nixpkgs#hello.drvPath"]).unwrap();
    let results = Checker::default().check_closure(&drv);
    assert!(results.len() > 100, "suspiciously small closure: {}", results.len());
    let bad: Vec<_> = results.iter().filter(|(_, r)| !r.as_ref().is_ok_and(|c| c.ok())).collect();
    assert!(bad.is_empty(), "{} of {} mismatched, first: {:#?}", bad.len(), results.len(), bad[0]);
}

/// Package names and versions, split as `builtins.parseDrvName` splits
/// them, for every name in the host store plus some edge cases.
#[test]
fn names_split_like_parse_drv_name() {
    use rhizo_core::graph::parse_name;
    use rhizo_core::json::{self, Json};
    if !have_nix() {
        return;
    }
    let mut names: Vec<String> = ["", "-", "a-", "-1", "x--1", "x-_y", "x-Ab", "x-1-y-2", "née-1.0", "a-b-c"]
        .map(str::to_owned)
        .to_vec();
    let mut from_store: Vec<String> = fs::read_dir("/nix/store")
        .unwrap()
        .filter_map(|e| e.ok()?.file_name().to_str()?.get(33..).map(str::to_owned))
        .collect();
    from_store.sort();
    from_store.dedup();
    names.extend(from_store.into_iter().take(20_000));
    let t = TempDir::new("names");
    let file = t.0.join("names.json");
    fs::write(&file, Json::Array(names.iter().cloned().map(Json::String).collect()).dump()).unwrap();
    let expr = format!(
        "map (n: let p = builtins.parseDrvName n; in [ p.name p.version ]) \
         (builtins.fromJSON (builtins.readFile {}))",
        file.display()
    );
    let out = nix_str(&["nix", "eval", "--impure", "--json", "--expr", &expr]).unwrap();
    let theirs = json::parse(&out).unwrap();
    let theirs = theirs.as_array().unwrap();
    assert_eq!(theirs.len(), names.len());
    for (name, t) in names.iter().zip(theirs) {
        let t = t.as_array().unwrap();
        let want = (t[0].as_str().unwrap(), t[1].as_str().unwrap());
        assert_eq!(parse_name(name), want, "{name:?}");
    }
    eprintln!("{} names split as Nix splits them", names.len());
}
