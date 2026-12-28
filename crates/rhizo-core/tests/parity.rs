//! Differential tests against a real Nix. Each test skips (and says so) when
//! `nix` is not on `PATH`, so they also pass inside a build sandbox.
//!
//! `RHIZO_PARITY_NIXPKGS=0` skips the tests that evaluate nixpkgs.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;

use rhizo_core::derivation::DrvHasher;
use rhizo_core::drv_graph::DrvGraph;
use rhizo_core::json::{self, Json};
use rhizo_core::store::{Checker, read_drv};
use rhizo_core::{drv_json, hash, nar, nixbase32, store_path};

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
    if !have_nix() {
        return;
    }
    if std::env::var("RHIZO_PARITY_NIXPKGS").as_deref() == Ok("0") {
        return eprintln!("skipping: RHIZO_PARITY_NIXPKGS=0");
    }
    let drv = nix_str(&["nix", "eval", "--raw", "nixpkgs#hello.drvPath"]).unwrap();
    assert!(json_roundtrip(&drv) > 100);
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
    use rhizo_core::flake_ref::to_url;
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

/// Flake references as attributes, compared with `builtins.parseFlakeRef`.
#[test]
fn flake_refs_parse_as_in_nix() {
    if !have_nix() {
        return;
    }
    let rev = "0e38b80e89954d74990f056730ca713b6d95cdd6";
    let refs = [
        "nixpkgs",
        "nixpkgs/nixos-unstable",
        "nixpkgs/a/b",
        "my-flake_2/v1.0/REV",
        "nixpkgs/REV",
        "1nixpkgs",
        "flake:nixpkgs",
        "flake:nixpkgs/x/REV",
        "flake:a/b/c",
        "flake:",
        "github:NixOS/nixpkgs",
        "github:NixOS",
        "github:NixOS/nixpkgs/nixos-26.11",
        "github:o/r/feature/x",
        "github:o/r/REV",
        "github:o/r?ref=x&dir=a/b",
        "github:o/r?rev=REV&host=gh.example",
        "github:o/r/x?ref=y",
        "github:o/r/x?rev=REV",
        "github:o/r?foo=1",
        "github:o/r/",
        "github:o//r",
        "github:o/r?dir=",
        "github:o%20x/r",
        "gitlab:o%2Fgroup/r",
        "sourcehut:~o/r",
        "git+https://x/y",
        "git+https://x/y.git?ref=main&rev=REV&dir=sub",
        "git+ssh://git@x/y?shallow=1&submodules=0",
        "git+file:///a/b?z=1&a=%20",
        "git://x/y",
        "git+https://x/y?lfs=1&allRefs=1&exportIgnore=1",
        "path:/a/b",
        "path:./sub",
        "path:///a",
        "path:/a%20b?lastModified=3&revCount=2&rev=REV",
        "path:/a?x=1",
        "path:..",
        "path:/a?lastModified=x",
        "https://x/y.tar.gz",
        "https://x/y",
        "https://x/y?a=b&dir=s&rev=REV",
        "tarball+https://x/y",
        "tarball+file:///x",
        "file+https://x/y.zip",
        "file:///x/y.tar.xz",
        "http://x/y.zip",
        "https://x/y?narHash=sha256-47DEQpj8HBSa%2B/TImW%2B5JCeuQeRkm5NMpJWZG3hSuFU%3D&lastModified=4&revCount=5",
        "https://x/y?name=z&unpack=1&q=1",
        "ftp://x/y",
        "nope+https://x/y",
        "",
        "a b",
        "./a",
        "/a/b",
        "x.y",
    ];
    // What Nix refuses cannot be caught, so each is asked for on its own.
    let nix = |r: &&str| {
        let expr = format!("builtins.parseFlakeRef \"{}\"", r.replace("REV", rev));
        let out = Command::new("nix").args(["eval", "--impure", "--json", "--expr", &expr]).output().unwrap();
        out.status.success().then(|| String::from_utf8(out.stdout).unwrap())
    };
    let theirs: Vec<Option<String>> = std::thread::scope(|s| {
        let ask = |part| s.spawn(move || Vec::from_iter(<[&str]>::iter(part).map(nix)));
        let parts: Vec<_> = refs.chunks(10).map(ask).collect();
        parts.into_iter().flat_map(|t| t.join().unwrap()).collect()
    });
    let mut bad = Vec::new();
    for (r, theirs) in refs.iter().zip(theirs) {
        let theirs = theirs.map(|t| rhizo_core::json::parse(&t).unwrap().dump());
        let url = r.replace("REV", rev);
        let ours = rhizo_core::flake_ref::parse(&url, true).ok();
        let ours = ours.filter(|_| !rhizo_core::flake_ref::is_relative(&url));
        let ours = ours.map(|attrs| rhizo_core::json::Json::Object(attrs).dump());
        if ours != theirs {
            bad.push(format!("{r}\n  rhizo: {ours:?}\n  nix:   {theirs:?}"));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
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

/// Removes the output paths of a derivation in JSON.
fn blank_outputs(drv: &mut Json) {
    let Json::Object(m) = drv else { panic!("not an object") };
    let Some(Json::Object(outputs)) = m.get_mut("outputs") else { panic!("no outputs") };
    let names: Vec<String> = outputs.keys().cloned().collect();
    for o in outputs.values_mut() {
        let Json::Object(o) = o else { panic!("not an object") };
        o.remove("path");
    }
    let Some(Json::Object(env)) = m.get_mut("env") else { panic!("no env") };
    for name in names {
        env.insert(name, Json::String(String::new()));
    }
}

/// Every derivation in the closure of `drv`, shown by Nix as JSON without
/// its output paths, must become the same file again.
fn json_roundtrip(drv: &str) -> usize {
    let shown = nix_str(&["nix", "derivation", "show", "--recursive", drv]).unwrap();
    let shown = json::parse(&shown).unwrap();
    let mut hasher = DrvHasher::new(read_drv);
    let all = shown.get("derivations").and_then(Json::as_object).unwrap();
    for (base, v) in all {
        let mut v = v.clone();
        blank_outputs(&mut v);
        let (name, mut drv) = drv_json::parse(&v).unwrap_or_else(|e| panic!("{base}: {e}"));
        let path = drv_json::complete(&name, &mut drv, &mut hasher).unwrap_or_else(|e| panic!("{base}: {e}"));
        assert_eq!(path.base_name(), *base);
        assert_eq!(drv.to_aterm().into_bytes(), fs::read(path.to_string()).unwrap(), "{base}");
    }
    all.len()
}

#[test]
fn derivations_from_json_match_nix() {
    if !have_nix() {
        return;
    }
    let expr = r#"let d = a: derivation ({ system = "x"; builder = "/b"; } // a); in d {
      name = "json-top"; __structuredAttrs = true; outputs = [ "out" "dev" ];
      list = [ 1 (-7) 2.5 0.1 1.0 true null "\n\t\"\\é" { a.b = [ ]; } ];
      nar = d { name = "nar"; outputHash = "sha256-9v7b6pvlx1WyNgmmyRbquy/NZUev21epOQBK3x6jFUM="; outputHashMode = "recursive"; };
      flat = d { name = "flat"; outputHash = builtins.hashString "sha1" "x"; outputHashAlgo = "sha1"; };
      md5 = d { name = "md5"; outputHash = builtins.hashString "md5" "x"; outputHashAlgo = "md5"; };
      sha512 = d { name = "sha512"; outputHash = builtins.hashString "sha512" "x"; outputHashAlgo = "sha512"; };
      plain = d { name = "plain"; outputs = [ "lib" "out" ]; args = [ "a\nb" ]; text = builtins.toFile "text" "hi"; };
    }"#;
    let drv = nix_str(&["nix-instantiate", "-E", expr]).unwrap();
    assert_eq!(json_roundtrip(&drv), 6);
}

#[test]
fn json_that_nix_refuses_is_refused() {
    if !have_nix() {
        return;
    }
    let good = r#"{"name":"rhizo-json","version":4,"system":"x","builder":"/b","args":[],"env":{"out":""},
        "outputs":{"out":{}},"inputs":{"drvs":{},"srcs":[]}}"#;
    let add = |text: &str| {
        let v = json::parse(text).unwrap();
        let (name, mut drv) = drv_json::parse(&v).ok()?;
        Some(drv_json::complete(&name, &mut drv, &mut DrvHasher::new(read_drv)).ok()?.to_string())
    };
    let nix_add = |text: &str| {
        let t = TempDir::new("drv-json");
        let file = t.0.join("drv.json");
        fs::write(&file, text).unwrap();
        let out = Command::new("nix")
            .args(["derivation", "add", "--dry-run"])
            .stdin(fs::File::open(&file).unwrap())
            .output()
            .unwrap();
        out.status.success().then(|| String::from_utf8(out.stdout).unwrap().trim().to_owned())
    };
    assert!(add(good).is_some());
    assert_eq!(add(good), nix_add(good));
    let fixed = good.replace(
        r#""out":{}"#,
        r#""out":{"method":"nar","hash":"sha256-9v7b6pvlx1WyNgmmyRbquy/NZUev21epOQBK3x6jFUM="}"#,
    );
    // A fixed output's variable can be missing.
    for text in [fixed.clone(), fixed.replace(r#""env":{"out":""}"#, r#""env":{}"#)] {
        assert!(add(&text).is_some());
        assert_eq!(add(&text), nix_add(&text));
    }
    for (from, to) in [
        (r#""env":{"out":""}"#, r#""env":{}"#),
        (r#""out":{}"#, r#""out":{"path":"00000000000000000000000000000000-rhizo-json"}"#),
        (r#""version":4"#, r#""version":3"#),
        ("rhizo-json", "bad name"),
        (r#""args":[]"#, r#""args":[1]"#),
        (r#""srcs":[]"#, r#""srcs":["/etc/passwd"]"#),
        (r#""builder":"/b","#, ""),
    ] {
        let bad = good.replace(from, to);
        assert_ne!(bad, good);
        assert_eq!(nix_add(&bad), None, "Nix takes {bad}");
        assert_eq!(add(&bad), None, "{bad}");
    }
    // Nix 2.36 replaces a wrong variable if the output has no path. Older ones
    // refuse it, and so does rhizo.
    assert_eq!(add(&good.replace(r#""env":{"out":""}"#, r#""env":{"out":"/wrong"}"#)), None);
    // Stricter than Nix: a misspelt key, and a number Nix would rewrite.
    for extra in [r#""structuredAtrs":{},"#, r#""structuredAttrs":{"x":1.50},"#] {
        assert_eq!(add(&good.replacen('{', &format!("{{{extra}"), 1)), None);
    }
}
