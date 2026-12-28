//! Substitution against caches written by a real Nix. Tests skip (and say
//! so) when `nix` is not on `PATH`. `RHIZO_NETWORK=0` skips the test that
//! talks to cache.nixos.org.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use rhizo_cache::keys::{self, PublicKey};
use rhizo_cache::substitute::{self, StoreRoot};
use rhizo_cache::{BinaryCache, CACHE_NIXOS_ORG};
use rhizo_core::{StorePath, nar};

fn run(args: &[&str]) -> String {
    let out = Command::new(args[0]).args(&args[1..]).output().expect("spawn");
    assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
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
        let p = std::env::temp_dir().join(format!("rhizo-cache-{tag}-{}", std::process::id()));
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

/// Two text paths, one referring to the other, plus an added source tree
/// with an executable and a symlink. None of them needs a build.
fn sample_paths(t: &Path) -> Vec<String> {
    let text = run(&[
        "nix",
        "eval",
        "--raw",
        "--expr",
        r#"builtins.toFile "rhizo-test-b" "refers to ${builtins.toFile "rhizo-test-a" "leaf"}""#,
    ]);
    let src = t.join("rhizo-test-src");
    fs::create_dir_all(src.join("bin")).unwrap();
    fs::write(src.join("bin/tool"), "#!/bin/sh\necho tool\n").unwrap();
    let exe = std::os::unix::fs::PermissionsExt::from_mode(0o755);
    fs::set_permissions(src.join("bin/tool"), exe).unwrap();
    std::os::unix::fs::symlink("bin/tool", src.join("link")).unwrap();
    fs::write(src.join("data"), vec![7u8; 100_000]).unwrap();
    let added = run(&["nix-store", "--add", src.to_str().unwrap()]);
    vec![text, added]
}

/// Writes a signed `file://` cache with `nix copy`; returns its URL and the
/// public key.
fn local_cache(t: &Path, compression: &str, paths: &[String]) -> (String, PublicKey) {
    let sk = t.join(format!("{compression}.sk"));
    fs::write(&sk, run(&["nix", "key", "generate-secret", "--key-name", "rhizo-test-1"])).unwrap();
    let pk = Command::new("nix")
        .args(["key", "convert-secret-to-public"])
        .stdin(fs::File::open(&sk).unwrap())
        .output()
        .unwrap();
    let pk = String::from_utf8(pk.stdout).unwrap();
    let dir = t.join(format!("cache-{compression}"));
    let to = format!("file://{}?compression={compression}&secret-key={}", dir.display(), sk.display());
    let mut args = vec!["nix", "copy", "--to", &to];
    args.extend(paths.iter().map(String::as_str));
    run(&args);
    (format!("file://{}", dir.display()), PublicKey::parse(pk.trim()).unwrap())
}

fn host_nar_hash(path: &str) -> [u8; 32] {
    nar::hash_path(Path::new(path)).unwrap().0
}

#[test]
fn substitutes_from_caches_nix_wrote() {
    if !have_nix() {
        return;
    }
    let t = TempDir::new("local");
    let paths = sample_paths(&t.0);
    let roots: Vec<StorePath> = paths.iter().map(|p| StorePath::parse(p).unwrap()).collect();
    for compression in ["xz", "zstd", "none"] {
        let (url, key) = local_cache(&t.0, compression, &paths);
        let cache = BinaryCache::new(&url);
        let store = StoreRoot::new(t.0.join(format!("root-{compression}")));
        let plan = substitute::plan(&cache, &[key], &store, &roots).unwrap();
        assert_eq!(plan.fetch.len(), 3, "{compression}: b, a and the source tree");
        // Dependencies first: rhizo-test-a before rhizo-test-b.
        let pos = |n: &str| plan.fetch.iter().position(|p| p.info.store_path.name() == n).unwrap();
        assert!(pos("rhizo-test-a") < pos("rhizo-test-b"));
        substitute::apply(&cache, &store, &plan, |_| {}).unwrap();
        for p in plan.fetch.iter().map(|p| &p.info.store_path) {
            assert!(store.is_valid(p));
            let got = nar::hash_path(&store.real_path(p)).unwrap().0;
            assert_eq!(got, host_nar_hash(&p.to_string()), "{compression}: {p}");
        }
        // Everything is valid now, so a second plan fetches nothing.
        assert!(substitute::plan(&cache, &[], &store, &roots).unwrap().fetch.is_empty());
    }
}

#[test]
fn rejects_unsigned_and_tampered() {
    if !have_nix() {
        return;
    }
    let t = TempDir::new("tamper");
    let paths = sample_paths(&t.0);
    let roots: Vec<StorePath> = paths.iter().map(|p| StorePath::parse(p).unwrap()).collect();
    let (url, key) = local_cache(&t.0, "none", &paths);
    let cache = BinaryCache::new(&url);
    let store = StoreRoot::new(t.0.join("root"));

    let other = PublicKey::parse(keys::CACHE_NIXOS_ORG_KEY).unwrap();
    let e = substitute::plan(&cache, &[other], &store, &roots).unwrap_err();
    assert_eq!(e.code(), "cache.untrusted");

    // Flip one byte inside the 100 kB file of the source tree's NAR (the
    // largest one). The narinfo signature still verifies and the NAR still
    // parses, so only the NAR hash check can catch it.
    let biggest = fs::read_dir(t.0.join("cache-none/nar"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .max_by_key(|p| fs::metadata(p).unwrap().len())
        .unwrap();
    let mut b = fs::read(&biggest).unwrap();
    let mid = b.len() / 2;
    assert_eq!(b[mid], 7, "middle of the NAR should be inside the data file");
    b[mid] ^= 1;
    fs::write(&biggest, b).unwrap();

    let plan = substitute::plan(&cache, &[key], &store, &roots).unwrap();
    let e = substitute::apply(&cache, &store, &plan, |_| {}).unwrap_err();
    assert_eq!(e.code(), "cache.integrity", "{e}");
    let src = plan.fetch.iter().find(|p| p.info.store_path.name() == "rhizo-test-src").unwrap();
    let src = &src.info.store_path;
    assert!(!store.is_valid(src));
    assert!(!store.real_path(src).exists());
    let leftovers: Vec<_> = fs::read_dir(store.root().join("nix/store"))
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .filter(|n| n.to_string_lossy().starts_with('.'))
        .collect();
    assert!(leftovers.is_empty(), "temporary files left: {leftovers:?}");

    // A NAR that doesn't even parse is an integrity failure too.
    let mut b = fs::read(&biggest).unwrap();
    b[8] ^= 1; // the "nix-archive-1" magic
    fs::write(&biggest, b).unwrap();
    let e = substitute::apply(&cache, &store, &plan, |_| {}).unwrap_err();
    assert_eq!(e.code(), "cache.integrity", "{e}");

    // One far larger than its signed size is given up on early: a file of
    // 1 TiB (sparse here), which would otherwise be written to disk.
    let mut b = nar::of_file(b"");
    let end = b.len() - 16; // the final ")"
    b.truncate(end);
    let huge = 1u64 << 40;
    b[end - 8..].copy_from_slice(&huge.to_le_bytes());
    fs::write(&biggest, &b).unwrap();
    fs::OpenOptions::new().write(true).open(&biggest).unwrap().set_len(b.len() as u64 + huge).unwrap();
    let e = substitute::apply(&cache, &store, &plan, |_| {}).unwrap_err();
    assert!(e.to_string().contains("larger than its signed size"), "{e}");
}

#[test]
fn substitutes_hello_from_cache_nixos_org() {
    if std::env::var("RHIZO_NETWORK").as_deref() == Ok("0") {
        return eprintln!("skipping: RHIZO_NETWORK=0");
    }
    if !have_nix() {
        return;
    }
    let hello = run(&["nix", "eval", "--raw", "nixpkgs#hello.outPath"]);
    let cache = BinaryCache::new(CACHE_NIXOS_ORG);
    let keys = [PublicKey::parse(keys::CACHE_NIXOS_ORG_KEY).unwrap()];
    let t = TempDir::new("hello");
    let store = StoreRoot::new(t.0.join("root"));
    let roots = [StorePath::parse(&hello).unwrap()];
    let plan = match substitute::plan(&cache, &keys, &store, &roots) {
        Ok(p) => p,
        Err(e) if ["cache.http", "cache.not-found"].contains(&e.code()) => {
            eprintln!("skipping: cache.nixos.org unreachable or lacks hello: {e}");
            return;
        }
        Err(e) => panic!("{e}"),
    };
    assert!(plan.fetch.iter().any(|p| p.info.store_path.name().starts_with("glibc-")));
    substitute::apply(&cache, &store, &plan, |_| {}).unwrap();
    assert!(store.real_path(&roots[0]).join("bin/hello").is_file());
}
