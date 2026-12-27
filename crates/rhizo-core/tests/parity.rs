//! Differential tests against a real Nix. Each test skips (and says so) when
//! `nix` is not on `PATH`, so they also pass inside a build sandbox.
//!
//! `RHIZO_PARITY_NIXPKGS=0` skips the tests that evaluate nixpkgs.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;

use rhizo_core::drv_graph::DrvGraph;
use rhizo_core::store::{Checker, read_drv};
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

/// Flake reference URLs for locked inputs, compared with
/// `builtins.flakeRefToString`.
#[test]
fn flake_ref_urls_match_nix() {
    use rhizo_core::flake_lock::to_url;
    use rhizo_core::json::{self, Json};
    if !have_nix() {
        return;
    }
    let h = "sha256-9v7b6pvlx1WyNgmmyRbquy/NZUev21epOQBK3x6jFUM=";
    let rev = "0e38b80e89954d74990f056730ca713b6d95cdd6";
    let cases = format!(
        r#"[
        {{"type":"github","owner":"NixOS","repo":"nixpkgs","rev":"{rev}","narHash":"{h}","lastModified":1797333387}},
        {{"type":"github","owner":"o","repo":"r","ref":"release-1.0","host":"gh.example","dir":"sub dir","narHash":"{h}"}},
        {{"type":"github","owner":"o.x","repo":"r_y","dir":"a:b@c?d#e+f!g$h&i(j)k*l,m;n=o~p%q/é"}},
        {{"type":"gitlab","owner":"o","repo":"r","rev":"{rev}","host":"gl.example","lastModified":2}},
        {{"type":"sourcehut","owner":"~o","repo":"r"}},
        {{"type":"git","url":"https://example.org/x.git","ref":"main","rev":"{rev}","revCount":3,"lastModified":7,"narHash":"{h}","submodules":true,"shallow":true}},
        {{"type":"git","url":"https://x/y?a=b%20c&z=1","ref":"main","dir":"sub"}},
        {{"type":"git","url":"file:///home/x/repo","dirtyRev":"abc-dirty","lastModified":1}},
        {{"type":"git","url":"git://x/y","lfs":true,"exportIgnore":true,"allRefs":true,"shallow":false}},
        {{"type":"path","path":"/a b/c+d?e#f~g!:@","lastModified":1,"narHash":"{h}","rev":"{rev}","revCount":4}},
        {{"type":"tarball","url":"https://example.org/x.tar.gz?a=b","narHash":"{h}","lastModified":3,"rev":"{rev}"}},
        {{"type":"tarball","url":"https://x/y.zip","dir":"d","unpack":false}},
        {{"type":"file","url":"https://example.org/x","narHash":"{h}","lastModified":3}},
        {{"type":"indirect","id":"nixpkgs","ref":"nixos-unstable","rev":"{rev}","narHash":"{h}"}},
        {{"type":"indirect","id":"nixpkgs","dir":"x"}}
    ]"#
    );
    let t = TempDir::new("flakerefs");
    let file = t.0.join("refs.json");
    fs::write(&file, &cases).unwrap();
    let expr =
        format!("map builtins.flakeRefToString (builtins.fromJSON (builtins.readFile {}))", file.display());
    let out = nix_str(&["nix", "eval", "--impure", "--json", "--expr", &expr]).unwrap();
    let theirs = json::parse(&out).unwrap();
    let ours = json::parse(&cases).unwrap();
    for (case, want) in ours.as_array().unwrap().iter().zip(theirs.as_array().unwrap()) {
        let Json::Object(attrs) = case else { panic!() };
        assert_eq!(to_url(attrs).as_deref(), want.as_str(), "{}", case.dump());
    }
}

/// A flake with `follows` (direct, nested, and through another input) and a
/// non-flake input, locked by Nix: every input path must resolve to the
/// store path that `builtins.getFlake` gives it, and the tree of direct
/// inputs must be the one `nix flake archive` reports.
#[test]
fn flake_lock_inputs_match_nix() {
    use rhizo_core::flake_lock::{self, LockFile};
    use rhizo_core::json::{self, Json};
    if !have_nix() {
        return;
    }
    let t = TempDir::new("flakelock");
    let d = |n: &str| t.0.join(n);
    for n in ["b", "c", "top"] {
        fs::create_dir_all(d(n)).unwrap();
    }
    let path = |n: &str| format!("path:{}", d(n).display());
    fs::write(d("b/flake.nix"), "{ outputs = _: { }; }").unwrap();
    fs::write(
        d("c/flake.nix"),
        format!(
            r#"{{ inputs.b.url = "{}"; inputs.b2.url = "{}"; outputs = _: {{ }}; }}"#,
            path("b"),
            path("b")
        ),
    )
    .unwrap();
    fs::write(
        d("top/flake.nix"),
        format!(
            r#"{{
              inputs.b.url = "{b}";
              inputs.c.url = "{c}";
              inputs.c.inputs.b.follows = "b";
              inputs.d.url = "{c}";
              inputs.e.url = "{c}";
              inputs.e.inputs.b.follows = "d/b";
              inputs.e.inputs.b2.follows = "";
              inputs.f.url = "{b}";
              inputs.f.flake = false;
              outputs = _: {{ }};
            }}"#,
            b = path("b"),
            c = path("c")
        ),
    )
    .unwrap();
    let top = d("top");
    let top_s = top.to_str().unwrap();
    nix(&["nix", "flake", "lock", top_s]).unwrap();
    let lock = LockFile::parse(&fs::read_to_string(top.join("flake.lock")).unwrap()).unwrap();
    let inputs = lock.inputs().unwrap();
    assert!(inputs.iter().any(|i| i.follows.is_some()), "the test flake should use follows");

    // Each input's store path, by evaluation.
    let attr = |p: &[String]| p.iter().map(|e| format!("inputs.\"{e}\"")).collect::<Vec<_>>().join(".");
    let fields: Vec<String> = inputs
        .iter()
        .filter(|i| !i.path.last().unwrap().is_empty())
        .map(|i| format!("\"{}\" = f.{}.outPath;", i.path.join("/"), attr(&i.path)))
        .collect();
    let expr = format!("let f = builtins.getFlake \"path:{top_s}\"; in {{ {} }}", fields.join(" "));
    let theirs =
        json::parse(&nix_str(&["nix", "eval", "--impure", "--json", "--expr", &expr]).unwrap()).unwrap();
    let mut checked = 0;
    for i in &inputs {
        let Some(want) = theirs.get(&i.path.join("/")) else { continue };
        let node = i.node.as_ref().unwrap_or_else(|| panic!("{:?} unresolved", i.path));
        // `follows = ""` means the root flake itself, which has no lock entry.
        let ours = match lock.nodes[node].locked.as_ref() {
            Some(l) => flake_lock::store_path(l).unwrap().to_string(),
            None => continue,
        };
        assert_eq!(Some(ours.as_str()), want.as_str(), "{}", i.path.join("/"));
        checked += 1;
    }
    assert!(checked >= 8, "only {checked} inputs checked");

    // The tree of direct inputs, as `nix flake archive` reports it.
    fn tree(lock: &LockFile, node: &str) -> Json {
        let mut inputs = std::collections::BTreeMap::new();
        for (name, r) in &lock.nodes[node].inputs {
            if let rhizo_core::flake_lock::InputRef::Node(n) = r {
                let mut sub = match tree(lock, n) {
                    Json::Object(m) => m,
                    _ => unreachable!(),
                };
                let p = rhizo_core::flake_lock::store_path(lock.nodes[n].locked.as_ref().unwrap()).unwrap();
                sub.insert("path".into(), Json::String(p.to_string()));
                inputs.insert(name.clone(), Json::Object(sub));
            }
        }
        Json::Object([("inputs".to_owned(), Json::Object(inputs))].into())
    }
    let archive = nix_str(&["nix", "flake", "archive", "--json", "--dry-run", top_s]).unwrap();
    let archive = json::parse(&archive).unwrap();
    assert_eq!(
        tree(&lock, &lock.root).dump(),
        Json::Object([("inputs".to_owned(), archive.get("inputs").unwrap().clone())].into()).dump()
    );
}

/// Changes one derivation or source at a time and compares the derivations
/// predicted to rebuild with those whose output paths really changed.
#[test]
fn rebuilds_match_what_nix_changes() {
    if !have_nix() {
        return;
    }
    let t = TempDir::new("rebuilds");
    let file = t.0.join("graph.nix");
    let expr = r#"{ changed ? "" }: let
      salt = name: if name == changed then "changed" else "";
      drv = name: inputs: extra: derivation ({
        name = "rhizo-test-${name}"; system = builtins.currentSystem; builder = "/bin/sh";
        inherit inputs; salt = salt name;
      } // extra);
      src = builtins.toFile "rhizo-test-src" "source ${salt "src"}";
      curl = drv "curl" [ src ] { };
      tarball = drv "tarball" [ curl ] {
        outputHashMode = "flat"; outputHashAlgo = "sha256";
        outputHash = builtins.hashString "sha256" (salt "tarball");
      };
      lib = drv "lib" [ tarball ] { outputs = [ "out" "dev" ]; };
      tool = drv "tool" [ curl lib.dev ] { };
      other = drv "other" [ src ] { };
      app = drv "app" [ lib tool other ] { };
    in app"#;
    fs::write(&file, expr).unwrap();
    let load = |changed: &str| {
        let root =
            nix_str(&["nix-instantiate", file.to_str().unwrap(), "--argstr", "changed", changed]).unwrap();
        DrvGraph::load([root], read_drv).unwrap()
    };
    let name = |p: &str| p.split_once("rhizo-test-").unwrap().1.trim_end_matches(".drv").to_owned();
    let outputs = |g: &DrvGraph| -> BTreeMap<String, Vec<String>> {
        g.paths().filter(|p| p.ends_with(".drv")).map(|p| (name(p), g.outputs(p).to_vec())).collect()
    };
    let before = load("");
    let outputs_before = outputs(&before);
    assert_eq!(outputs_before.len(), 6);
    for changed in ["src", "curl", "tarball", "lib", "tool", "other", "app"] {
        let paths = before.paths().filter(|p| name(p) == changed).collect();
        let mut predicted: BTreeSet<String> = before.rebuilds(&paths).iter().map(|r| name(r.drv)).collect();
        if changed != "src" {
            predicted.insert(changed.to_owned());
        }
        let after = outputs(&load(changed));
        let actual: BTreeSet<String> =
            after.into_iter().filter(|(n, outs)| outputs_before[n] != *outs).map(|(n, _)| n).collect();
        assert_eq!(predicted, actual, "changing {changed}");
    }
}
