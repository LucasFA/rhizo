//! Building in rhizo's sandbox, compared with Nix building the same
//! derivations. Tests skip (and say so) without `nix` or `bwrap`.
//!
//! `cargo test -- --ignored` also runs the slow network test that rebuilds
//! nixpkgs' `hello` and compares it with cache.nixos.org.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use rhizo_build::BuildError;
use rhizo_build::host::{self, Target};
use rhizo_build::realise::{self, Planner};
use rhizo_build::sandbox::Sandbox;
use rhizo_cache::keys::{self, PublicKey};
use rhizo_cache::{BinaryCache, CACHE_NIXOS_ORG};
use rhizo_core::evaluated::Evaluated;
use rhizo_core::store_root::StoreRoot;
use rhizo_core::{StorePath, hash, json, nar};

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
    match host::settings().and_then(Sandbox::detect) {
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
    let evaluated = Evaluated::default();
    let mut planner = Planner::new(cache, &[], store, sb, &evaluated);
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

/// Serves the files of `dir` over HTTP until the tests end, and returns the
/// URL. Fixed-output builders share the host's network in both sandboxes.
fn serve(dir: PathBuf) -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut lines = BufReader::new(&stream).lines().map_while(Result::ok);
            let request = lines.next().unwrap_or_default();
            lines.take_while(|l| !l.is_empty()).for_each(drop);
            let name = request.split(' ').nth(1).unwrap_or("/").trim_start_matches('/').to_owned();
            let (status, body) =
                fs::read(dir.join(name)).map_or(("404 Not Found", Vec::new()), |b| ("200 OK", b));
            let head =
                format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
            let _ = stream.write_all(head.as_bytes()).and_then(|()| stream.write_all(&body));
        }
    });
    url
}

#[test]
fn builtin_fetchurl_matches_nix() {
    let Some(sb) = sandbox() else { return };
    let t = TempDir::new("fetchurl");
    let file = t.0.join("script");
    fs::write(&file, "#!/bin/sh\n").unwrap();
    let nar = t.0.join("script.nar.xz");
    let pack = format!("nix-store --dump {} | xz > {}", file.display(), nar.display());
    run(&["sh", "-c", &pack]);
    let flat = hash::hex(&hash::sha256(b"#!/bin/sh\n"));
    let recursive = hash::hex(&nar::hash_path(&file).unwrap().0);
    fs::set_permissions(&file, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let executable = hash::hex(&nar::hash_path(&file).unwrap().0);
    let server = serve(t.0.clone());
    for (name, file, mode, hash, extra) in [
        ("plain", "script", "flat", flat, ""),
        ("executable", "script", "recursive", executable, "executable = true;"),
        ("unpack", "script.nar.xz", "recursive", recursive, "unpack = true;"),
    ] {
        let expr = format!(
            r#"derivation {{
              name = "rhizo-test-fetchurl-{name}"; system = "builtin"; builder = "builtin:fetchurl";
              url = "{server}/{file}"; {extra}
              outputHashMode = "{mode}"; outputHashAlgo = "sha256"; outputHash = "{hash}";
            }}"#
        );
        assert_same_as_nix(&t.0, &sb, &instantiate(&t.0, name, &expr));
    }
}

#[test]
fn impossible_builds_are_refused_when_planning() {
    let Some(mut sb) = sandbox() else { return };
    let t = TempDir::new("refuse");
    let store = StoreRoot::new(t.0.join("root"));
    let expr = |name: &str, extra: &str| {
        format!(
            r#"derivation ({{
              name = "rhizo-test-{name}"; system = builtins.currentSystem; builder = "/bin/sh";
              args = [ "-c" "echo > $out" ];
            }} // {{ {extra} }})"#
        )
    };
    for (name, extra, why) in [
        ("other-system", r#"system = "riscv128-plan9";"#, "riscv128-plan9"),
        ("feature", r#"requiredSystemFeatures = [ "big-parallel" "warp" ];"#, "features warp,"),
        ("attrs", r#"__structuredAttrs = true; requiredSystemFeatures = [ "warp" ];"#, "features warp,"),
        ("uids", r#"requiredSystemFeatures = [ "uid-range" ];"#, "features uid-range,"),
        ("builtin", r#"builder = "builtin:nonesuch";"#, "nonesuch"),
    ] {
        let drv = instantiate(&t.0, name, &expr(name, extra));
        let cache = empty_cache();
        let evaluated = Evaluated::default();
        let mut planner = Planner::new(&cache, &[], &store, &sb, &evaluated);
        let e = planner.add_target(&Target { drv_path: drv, outputs: Default::default() }).unwrap_err();
        assert_eq!(e.code(), "build.unsupported", "{name}: {e}");
        assert!(e.to_string().contains(why), "{name}: {e}");
    }
    // A feature the host has is no obstacle.
    sb.features.insert("warp".into());
    let drv = instantiate(&t.0, "ok", &expr("ok", r#"requiredSystemFeatures = [ "warp" ];"#));
    realise(&store, &sb, &empty_cache(), &drv).unwrap();
}

#[test]
fn adds_and_builds_a_derivation_nix_never_saw() {
    let Some(sb) = sandbox() else { return };
    let t = TempDir::new("add");
    let store = StoreRoot::new(t.0.join("root"));
    let base = |p: &str| p.trim_start_matches("/nix/store/").to_owned();
    // It uses a source and a derivation from the host store, which has a
    // source of its own.
    let expr = r#"derivation { name = "rhizo-test-add-dep"; system = builtins.currentSystem; builder = "/bin/sh";
      args = [ "-c" "read x < ${builtins.toFile "inner" "hi\n"}; echo $x > $out" ]; }"#;
    let dep = instantiate(&t.0, "dep", expr).to_string();
    let dep_out = run(&["nix-store", "-q", "--outputs", &dep]);
    let src_file = t.0.join("outer");
    fs::write(&src_file, "there\n").unwrap();
    let src = run(&["nix-store", "--add", src_file.to_str().unwrap()]);
    let system = run(&["nix", "config", "show", "system"]);
    let text = |name: &str, dep: &str, dep_out: &str| {
        format!(
            r#"{{"name":"{name}","version":4,"system":"{system}","builder":"/bin/sh",
              "args":["-c","read a < {dep_out}; read b < {src}; echo $a $b > $out"],
              "env":{{"out":""}},"outputs":{{"out":{{}}}},
              "inputs":{{"drvs":{{"{}":{{"outputs":["out"],"dynamicOutputs":{{}}}}}},"srcs":["{}"]}}}}"#,
            base(dep),
            base(&src)
        )
    };
    let add =
        |text: &str, dry_run| rhizo_build::add::add(&store, &json::parse(text).unwrap(), dry_run).unwrap();

    // A name that no earlier run has used.
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let first = text(&format!("rhizo-test-add-{now}"), &dep, &dep_out);
    let dry = add(&first, true);
    assert!(!store.root().exists(), "a dry run writes nothing");
    let ours = add(&first, false);
    assert_eq!(ours.drv_path, dry.drv_path);
    assert!(!Path::new(&ours.drv_path.to_string()).exists(), "the host store has it already");
    assert_eq!(add(&first, false).drv_path, ours.drv_path, "adding it again changes nothing");

    // One that depends on the first, which is only in our store.
    let second = text("rhizo-test-add-2", &ours.drv_path.to_string(), &ours.outputs["out"]);
    let second = add(&second, false);
    realise(&store, &sb, &empty_cache(), &second.drv_path).unwrap();
    let out = StorePath::parse(&second.outputs["out"]).unwrap();
    assert_eq!(fs::read_to_string(store.real_path(&out)).unwrap(), "hi there there\n");

    // Nix, given the first, writes and records the same file, and builds the
    // same output.
    let file = t.0.join("first.json");
    fs::write(&file, &first).unwrap();
    let theirs = run(&["sh", "-c", &format!("nix derivation add < {}", file.display())]);
    assert_eq!(theirs, ours.drv_path.to_string());
    let info = store.info(&ours.drv_path).unwrap();
    let their_info = host::path_info(&ours.drv_path).unwrap();
    assert_eq!(
        (info.nar_hash, info.nar_size, info.references, info.ca),
        (their_info.nar_hash, their_info.nar_size, their_info.references, their_info.ca)
    );
    let real = store.real_path(&ours.drv_path);
    assert_eq!(nar::hash_path(&real).unwrap().0, info.nar_hash);
    assert_same_as_nix(&t.0, &sb, &ours.drv_path);
}

#[test]
fn a_failure_stops_other_builds() {
    let Some(sb) = sandbox() else { return };
    let t = TempDir::new("failfast");
    // One build never ends. The other fails when the first has started, which
    let expr = r#"let
        d = name: script: extra: derivation ({
          name = "rhizo-test-failfast-${name}"; system = builtins.currentSystem;
          builder = "/bin/sh"; args = [ "-c" script ];
        } // extra);
      in d "top" "echo > $out" {
        endless = d "endless" "echo started; while :; do :; done" { };
        fails = d "fails" "i=0; while [ $i -lt 300000 ]; do i=$((i+1)); done; exit 3" { };
      }"#;
    let drv = instantiate(&t.0, "failfast", expr);
    let store = StoreRoot::new(t.0.join("root"));
    let start = std::time::Instant::now();
    let e = realise(&store, &sb, &empty_cache(), &drv).unwrap_err();
    // The error is the one of the build that failed, not of the one stopped.
    assert!(e.to_string().contains("rhizo-test-failfast-fails.drv"), "{e}");
    assert!(e.to_string().contains("exit status: 3"), "{e}");
    assert!(start.elapsed().as_secs() < 60);
    let logs = fs::read_dir(store.var_dir().join("logs")).unwrap().map(|f| f.unwrap().path());
    let endless = logs.into_iter().find(|p| p.to_str().unwrap().contains("endless")).expect("it started");
    assert_eq!(fs::read_to_string(endless).unwrap(), "started\n");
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
    let evaluated = Evaluated::default();
    let mut planner = Planner::new(&cache, &[], &store, &sb, &evaluated);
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

/// Another program can still have the shell open that was just downloaded.
#[test]
fn a_busy_shell_is_tried_again() {
    use std::os::unix::fs::PermissionsExt;
    let Some(sb) = sandbox() else { return };
    let t = TempDir::new("busy");
    let store = StoreRoot::new(t.0.join("root"));
    let drv = |name: &str| {
        let expr = format!(
            r#"derivation {{
              name = "rhizo-test-busy-{name}"; system = builtins.currentSystem; builder = "/bin/sh";
              args = [ "-c" "echo > $out" ];
            }}"#
        );
        instantiate(&t.0, name, &expr)
    };
    realise(&store, &sb, &empty_cache(), &drv("first")).unwrap();
    let (path, file) = sb.shell.clone().unwrap();
    let shell = store.real_path(&path).join(file);
    std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o755)).unwrap();
    let open = std::fs::OpenOptions::new().append(true).open(&shell).unwrap();
    std::thread::scope(|s| {
        s.spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(150));
            drop(open);
        });
        realise(&store, &sb, &empty_cache(), &drv("second")).unwrap();
    });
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
    let evaluated = Evaluated::default();
    let mut planner = Planner::new(&cache, &keys, &store, &sb, &evaluated);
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
