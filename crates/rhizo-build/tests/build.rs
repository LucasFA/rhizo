//! Building in rhizo's sandbox, compared with Nix building the same
//! derivations. Tests skip (and say so) without `nix` or `bwrap`.
//!
//! `cargo test -- --ignored` also runs the slow network test that rebuilds
//! nixpkgs' `hello` and compares it with cache.nixos.org.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use rhizo_build::BuildError;
use rhizo_build::host::{self, Target};
use rhizo_build::realise::{self, Planner};
use rhizo_build::sandbox::Sandbox;
use rhizo_cache::keys::{self, PublicKey};
use rhizo_cache::{BinaryCache, CACHE_NIXOS_ORG};
use rhizo_core::store_root::StoreRoot;
use rhizo_core::{StorePath, hash, nar};

fn run(args: &[&str]) -> String {
    let out = Command::new(args[0]).args(&args[1..]).output().expect("spawn");
    assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

fn sandbox() -> Option<Sandbox> {
    if !Command::new("nix").arg("--version").output().is_ok_and(|o| o.status.success()) {
        eprintln!("skipping: nix not found");
        return None;
    }
    match host::sandbox_shell().and_then(Sandbox::detect) {
        Ok(s) => Some(s),
        Err(e) => {
            eprintln!("skipping: {e}");
            None
        }
    }
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!("rhizo-build-{tag}-{}", std::process::id()));
        nar::remove_tree(&p).unwrap();
        fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = nar::remove_tree(&self.0);
    }
}

/// A cache that has nothing, so every input comes from the host store.
fn empty_cache() -> BinaryCache {
    BinaryCache::new("file:///nonexistent-rhizo-test-cache")
}

fn instantiate(t: &Path, name: &str, expr: &str) -> StorePath {
    let f = t.join(format!("{name}.nix"));
    fs::write(&f, expr).unwrap();
    StorePath::parse(&run(&["nix-instantiate", f.to_str().unwrap()])).unwrap()
}

fn realise(store: &StoreRoot, sb: &Sandbox, cache: &BinaryCache, drv: &StorePath) -> Result<(), BuildError> {
    let mut planner = Planner::new(cache, &[], store, sb);
    planner.add_target(&Target { drv_path: drv.clone(), outputs: Default::default() })?;
    realise::apply(cache, store, sb, &planner.finish(), 2, |_| {})
}

/// Builds `drv` with rhizo and with the host's Nix, and checks that every
/// output has the same NAR hash and references.
fn assert_same_as_nix(t: &Path, sb: &Sandbox, drv: &StorePath) {
    let store = StoreRoot::new(t.join(format!("root-{}", drv.name())));
    realise(&store, sb, &empty_cache(), drv).unwrap_or_else(|e| panic!("{drv}: {e}"));
    for theirs in run(&["nix-store", "--realise", &drv.to_string()]).lines() {
        let p = StorePath::parse(theirs).unwrap();
        let ours = store.info(&p).unwrap_or_else(|| panic!("{p} not valid in rhizo's store"));
        let (their_hash, _) = nar::hash_path(Path::new(theirs)).unwrap();
        assert_eq!(ours.nar_hash, their_hash, "{p}: contents differ from Nix's build");
        let their_refs: Vec<StorePath> = run(&["nix-store", "-q", "--references", theirs])
            .lines()
            .map(|l| StorePath::parse(l).unwrap())
            .collect();
        let mut their_refs = their_refs;
        their_refs.sort();
        assert_eq!(ours.references, their_refs, "{p}: references differ");
    }
}

#[test]
fn plain_derivation_matches_nix() {
    let Some(sb) = sandbox() else { return };
    let t = TempDir::new("plain");
    let drv = instantiate(
        &t.0,
        "plain",
        r#"let
          # Built first: the planner must recurse into input derivations.
          dep = derivation {
            name = "rhizo-test-plain-dep";
            system = builtins.currentSystem;
            builder = "/bin/sh";
            args = [ "-c" "echo dependency > $out" ];
          };
          src = builtins.toFile "rhizo-test-src" "an input source";
        in derivation {
          name = "rhizo-test-plain";
          system = builtins.currentSystem;
          builder = "/bin/sh";
          outputs = [ "out" "doc" ];
          passAsFile = [ "script" ];
          script = "passed as a file";
          inherit dep src;
          args = [ "-c" ''
            read -r line < "$scriptPath"
            echo "$line" > $doc
            echo "pwd=$PWD home=$HOME path=$PATH tmp=$TMPDIR cores-set=''${NIX_BUILD_CORES:+yes}" > $out
            echo "doc is at $doc" >> $out
            read -r d < $dep; echo "dep says $d, from $dep" >> $out
            read -r s < $src; echo "src says $s" >> $out
            while read -r l; do echo "passwd: $l"; done < /etc/passwd >> $out
            for f in /nix/store/*; do echo "visible: $f"; done >> $out
          '' ];
        }"#,
    );
    assert_same_as_nix(&t.0, &sb, &drv);
}

#[test]
fn structured_attrs_match_nix() {
    let Some(sb) = sandbox() else { return };
    let t = TempDir::new("structured");
    let bash = fs::canonicalize(run(&["sh", "-c", "command -v bash"])).unwrap();
    let bash_store = bash.ancestors().find(|a| a.parent() == Some(Path::new("/nix/store"))).unwrap();
    let expr = format!(
        r#"derivation {{
          name = "rhizo-test-structured";
          system = builtins.currentSystem;
          builder = "${{builtins.storePath {bash_store}}}/bin/bash";
          __structuredAttrs = true;
          outputs = [ "out" "dev" ];
          str = "it's \"quoted\"\n";
          n = 42;
          f = 1.5;
          yes = true;
          no = false;
          nothing = null;
          list = [ "a" 2 true ];
          nested = [ [ "x" ] ];
          obj = {{ k = "v"; "k'2" = 7; }};
          deep = {{ x = {{ }}; }};
          "not-a-name" = "skipped";
          args = [ "-c" ''
            source "$NIX_ATTRS_SH_FILE"
            {{
              echo "sh:"; printf '%s\n' "$(<"$NIX_ATTRS_SH_FILE")"
              echo "json:"; printf '%s\n' "$(<"$NIX_ATTRS_JSON_FILE")"
              declare -p str n yes no nothing list obj outputs
              echo "out-env=''${{out:-unset}}"
            }} > "''${{outputs[out]}}"
            echo dev > "''${{outputs[dev]}}"
          '' ];
        }}"#,
        bash_store = bash_store.display()
    );
    let drv = instantiate(&t.0, "structured", &expr);
    assert_same_as_nix(&t.0, &sb, &drv);
}

/// The store path of the bash that runs the tests, and its executable.
fn bash() -> String {
    let bash = fs::canonicalize(run(&["sh", "-c", "command -v bash"])).unwrap();
    let store = bash.ancestors().find(|a| a.parent() == Some(Path::new("/nix/store"))).unwrap();
    format!("(builtins.storePath {})", store.display())
}

#[test]
fn exported_reference_graphs_match_nix() {
    let Some(sb) = sandbox() else { return };
    let t = TempDir::new("graph");
    let common = r#"
      sys = { system = builtins.currentSystem; builder = "/bin/sh"; };
      src = builtins.toFile "rhizo-test-graph-src" "a text source";
      fixed = derivation (sys // {
        name = "rhizo-test-graph-fixed"; args = [ "-c" "echo hello > $out" ];
        outputHashMode = "recursive"; outputHashAlgo = "sha256"; outputHash = "HASH";
      });
      dep = derivation (sys // {
        name = "rhizo-test-graph-dep"; outputs = [ "out" "dev" ];
        args = [ "-c" "echo $dev ${fixed} $out > $out; echo ${bash} ${src} > $dev" ];
      });"#;
    let hello = t.0.join("hello");
    fs::write(&hello, "hello\n").unwrap();
    let common = common.replace("HASH", &hash::hex(&nar::hash_path(&hello).unwrap().0));
    let bash = bash();
    let files = format!(
        r#"let bash = {bash}; {common} in derivation (sys // {{
          name = "rhizo-test-graph-files";
          exportReferencesGraph = [ "one" dep "two" "${{dep.dev}}" ];
          args = [ "-c" ''
            for f in one two; do echo "$f:"; while read -r l; do echo "$l"; done < $f; done > $out
          '' ];
        }})"#
    );
    assert_same_as_nix(&t.0, &sb, &instantiate(&t.0, "files", &files));
    let attrs = format!(
        r#"let bash = {bash}; {common} in derivation {{
          name = "rhizo-test-graph-attrs"; system = builtins.currentSystem;
          builder = "${{bash}}/bin/bash";
          __structuredAttrs = true;
          exportReferencesGraph = {{ list = [ dep src ]; string = "${{dep.dev}}"; inside = [ "${{bash}}/bin" ]; }};
          args = [ "-c" ''
            source "$NIX_ATTRS_SH_FILE"
            printf '%s\n' "$(<"$NIX_ATTRS_JSON_FILE")" "$(<"$NIX_ATTRS_SH_FILE")" > "''${{outputs[out]}}"
          '' ];
        }}"#
    );
    assert_same_as_nix(&t.0, &sb, &instantiate(&t.0, "attrs", &attrs));
}

#[test]
fn fixed_output_hash_is_checked() {
    let Some(sb) = sandbox() else { return };
    let t = TempDir::new("fixed");
    let fod = |name: &str, h: &str| {
        format!(
            r#"derivation {{
              name = "{name}"; system = builtins.currentSystem; builder = "/bin/sh";
              args = [ "-c" "echo hello > $out" ];
              outputHashMode = "flat"; outputHashAlgo = "sha256"; outputHash = "{h}";
            }}"#
        )
    };
    let good = hash::hex(&hash::sha256(b"hello\n"));
    let store = StoreRoot::new(t.0.join("root"));
    let drv = instantiate(&t.0, "good", &fod("rhizo-test-fixed", &good));
    realise(&store, &sb, &empty_cache(), &drv).unwrap();

    // Old algorithms, flat and over the NAR, in outputs that Nix accepts too.
    for (algo, mode, h) in [
        ("sha1", "flat", "f572d396fae9206628714fb2ce00f72e94f2258f"),
        ("md5", "flat", "b1946ac92492d2347c6235b4d2611184"),
        (
            "sha512",
            "flat",
            "e7c22b994c59d9cf2b48e549b1e24666636045930d3da7c1acb299d1c3b7f931f94aae41edda2c2b207a36e10f8bcb8d45223e54878f5b316e7ce3b6bc019629",
        ),
        ("sha1", "recursive", "NAR"),
    ] {
        let h = if h == "NAR" {
            let f = t.0.join("hello");
            fs::write(&f, "hello\n").unwrap();
            run(&["nix", "hash", "path", "--type", algo, "--base16", f.to_str().unwrap()])
        } else {
            h.to_owned()
        };
        let expr = fod(&format!("rhizo-test-{algo}-{mode}"), &h)
            .replace("\"sha256\"", &format!("{algo:?}"))
            .replace("\"flat\"", &format!("{mode:?}"));
        assert_same_as_nix(&t.0, &sb, &instantiate(&t.0, &format!("{algo}-{mode}"), &expr));
    }

    let bad = hash::hex(&hash::sha256(b"something else\n"));
    let drv = instantiate(&t.0, "bad", &fod("rhizo-test-fixed-bad", &bad));
    let e = realise(&store, &sb, &empty_cache(), &drv).unwrap_err();
    assert_eq!(e.code(), "build.output", "{e}");
    assert!(e.to_string().contains("hash mismatch"), "{e}");
}

#[test]
fn independent_builds_overlap() {
    let Some(sb) = sandbox() else { return };
    let t = TempDir::new("parallel");
    // Three leaves that take a while, and a root that needs them all.
    let drv = instantiate(
        &t.0,
        "parallel",
        r#"let
          sys = { system = builtins.currentSystem; builder = "/bin/sh"; };
          leaf = n: derivation (sys // {
            name = "rhizo-test-parallel-${toString n}";
            args = [ "-c" "read -t 1 x < /dev/zero; echo ${toString n} > $out" ];
          });
        in derivation (sys // {
          name = "rhizo-test-parallel";
          leaves = map leaf [ 1 2 3 ];
          args = [ "-c" "for l in $leaves; do read -r n < $l; echo $n; done > $out" ];
        })"#,
    );
    let store = StoreRoot::new(t.0.join("root"));
    let cache = empty_cache();
    let mut planner = Planner::new(&cache, &[], &store, &sb);
    planner.add_target(&Target { drv_path: drv.clone(), outputs: Default::default() }).unwrap();
    let plan = planner.finish();
    let (mut running, mut peak) = (0, 0);
    realise::apply(&cache, &store, &sb, &plan, 3, |e| match e {
        realise::Event::Building { drv: d } => {
            assert!(*d != drv || running == 0, "the root started before its leaves were done");
            running += 1;
            peak = peak.max(running);
        }
        realise::Event::Valid { path, .. } if path.name().contains("parallel") => running -= 1,
        _ => {}
    })
    .unwrap();
    assert_eq!(peak, 3);
    let root = &plan.targets[0].1["out"];
    assert_eq!(fs::read_to_string(store.real_path(root)).unwrap(), "1\n2\n3\n");
}

#[test]
fn failing_builder_reports_its_log() {
    let Some(sb) = sandbox() else { return };
    let t = TempDir::new("fail");
    let drv = instantiate(
        &t.0,
        "fail",
        r#"derivation {
          name = "rhizo-test-fail"; system = builtins.currentSystem; builder = "/bin/sh";
          args = [ "-c" "echo doomed >&2; exit 3" ];
        }"#,
    );
    let store = StoreRoot::new(t.0.join("root"));
    let e = realise(&store, &sb, &empty_cache(), &drv).unwrap_err();
    assert_eq!(e.code(), "build.failed", "{e}");
    assert!(e.to_string().contains("doomed"), "{e}");
}

#[test]
#[ignore = "downloads about 100 MiB from cache.nixos.org"]
fn rebuilt_hello_matches_cache_nixos_org() {
    let Some(sb) = sandbox() else { return };
    let t = TempDir::new("hello");
    let store = StoreRoot::new(t.0.join("root"));
    let cache = BinaryCache::new(CACHE_NIXOS_ORG);
    let keys = [PublicKey::parse(keys::CACHE_NIXOS_ORG_KEY).unwrap()];
    let target = host::resolve("nixpkgs#hello").unwrap();
    let mut planner = Planner::new(&cache, &keys, &store, &sb);
    planner.rebuild(target.drv_path.clone());
    planner.add_target(&target).unwrap();
    let plan = planner.finish();
    assert_eq!(plan.builds().count(), 1);
    realise::apply(&cache, &store, &sb, &plan, 1, |_| {}).unwrap();
    let out = &plan.targets[0].1["out"];
    let theirs = cache.narinfo(out).unwrap().expect("hello in cache.nixos.org");
    assert_eq!(store.info(out).unwrap().nar_hash, theirs.nar_hash);
    assert_eq!(store.info(out).unwrap().references, theirs.references);
}
