//! What a program gets from `builtins.fetchGit`, `fetchTree`, `getFlake` and
//! the like, compared with `nix eval`. Skips (and says so) without `nix`;
//! `RHIZO_NETWORK=0` skips the ones that download.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

use rhizo_core::nar;
use rhizo_eval::{Options, run};

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> TempDir {
        let dir = std::env::temp_dir().join(format!("rhizo-fetch-{name}-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        TempDir(dir.canonicalize().unwrap())
    }

    fn write(&self, name: &str, text: &str) {
        let path = self.0.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = nar::remove_tree(&self.0);
    }
}

fn have_nix() -> bool {
    let ok = Command::new("nix").arg("--version").output().is_ok_and(|o| o.status.success());
    if !ok {
        eprintln!("skipping: nix not found");
    }
    ok
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=Test", "-c", "user.email=test@example.org", "-c", "init.defaultBranch=main"])
        .args(["-c", "protocol.file.allow=always"])
        .args(args)
        .env("GIT_COMMITTER_DATE", "2024-02-03T04:05:06Z")
        .output()
        .unwrap();
    assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
}

fn from_nix(expr: &str, pure: bool, cache: &Path) -> Result<String, String> {
    let out = Command::new("nix")
        .args(["--extra-experimental-features", "nix-command flakes fetch-tree", "eval", "--raw"])
        .arg(if pure { "--pure-eval" } else { "--impure" })
        .args(["--expr", expr])
        .env("XDG_CACHE_HOME", cache)
        .output()
        .unwrap();
    let text = |bytes| String::from_utf8(bytes).unwrap();
    if out.status.success() { Ok(text(out.stdout)) } else { Err(text(out.stderr)) }
}

fn ours(expr: &str, pure: bool) -> Result<String, String> {
    let options = Options { pure, fetch: rhizo_build::installable::fetcher(), ..Options::default() };
    run(options, |eval| {
        let v = eval.eval_str(expr, "/").and_then(|v| eval.to_text(&v));
        v.map_err(|e| format!("{} ({})", eval.explain(&e), e.code))
    })
}

static CACHES: AtomicUsize = AtomicUsize::new(0);

/// Expressions for something that JSON can show.
fn compare(exprs: &[String], pure: bool) {
    // Nix keeps the path of a commit, although its submodules can be on
    // others when they are checked out.
    let cache = TempDir::new(&format!("cache-{}", CACHES.fetch_add(1, Ordering::Relaxed)));
    let mut wrong = String::new();
    for expr in exprs {
        let expr = format!("builtins.toJSON ({expr})");
        match (from_nix(&expr, pure, &cache.0), ours(&expr, pure)) {
            (Ok(nix), Ok(ours)) if nix == ours => (),
            (Err(_), Err(ours)) if !ours.contains("(eval.unsupported)") => (),
            (nix, ours) => wrong += &format!("{expr}\n  nix:   {nix:?}\n  rhizo: {ours:?}\n"),
        }
    }
    assert!(wrong.is_empty(), "\n{wrong}");
}

/// All about a source, and which files are in it.
fn about(call: &str) -> String {
    format!(
        "let s = {call}; files = d: builtins.mapAttrs (n: t: if t == \"directory\" then files (d + \"/${{n}}\") \
         else t) (builtins.readDir d); in [ s.outPath (removeAttrs s [ \"outPath\" ]) (files s.outPath) ]"
    )
}

#[test]
fn repositories() {
    if !have_nix() {
        return;
    }
    let dir = TempDir::new("git");
    let repo = dir.0.join("repo");
    fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "--quiet"]);
    dir.write("repo/a", "a");
    dir.write("repo/doc/b", "b");
    dir.write("repo/doc/keep/c", "c");
    dir.write("repo/tests/d", "d");
    dir.write("repo/.gitattributes", "/doc/b export-ignore\ntests export-ignore\n");
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "--quiet", "-m", "one"]);
    git(&repo, &["tag", "v1"]);
    git(&repo, &["branch", "other"]);
    dir.write("repo/e", "e");
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "--quiet", "-m", "two"]);
    let rev = |name: &str| {
        let out = Command::new("git").arg("-C").arg(&repo).args(["rev-parse", name]).output().unwrap();
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    let (path, one, two) = (repo.display(), rev("v1"), rev("HEAD"));
    let calls = [
        format!("fetchGit {path}"),
        format!("fetchGit \"{path}\""),
        format!("fetchGit \"file://{path}\""),
        format!("fetchGit {{ url = {path}; }}"),
        format!("fetchGit {{ url = {path}; exportIgnore = false; }}"),
        format!("fetchGit {{ url = {path}; name = \"other-name\"; }}"),
        format!("fetchGit {{ url = {path}; ref = \"other\"; }}"),
        format!("fetchGit {{ url = {path}; ref = \"refs/tags/v1\"; }}"),
        format!("fetchGit {{ url = {path}; rev = \"{one}\"; }}"),
        format!("fetchGit {{ url = {path}; rev = \"{one}\"; shallow = true; }}"),
        format!("fetchGit {{ url = {path}; rev = \"{two}\"; ref = \"main\"; }}"),
        format!("fetchGit {{ url = {path}; type = \"git\"; }}"),
        format!("fetchTree {{ type = \"git\"; url = \"file://{path}\"; }}"),
        format!("fetchTree {{ type = \"git\"; url = \"file://{path}\"; rev = \"{one}\"; }}"),
        format!("fetchTree {{ type = \"git\"; url = \"file://{path}\"; rev = \"{one}\"; name = \"x\"; }}"),
        format!("fetchTree {{ url = \"file://{path}\"; }}"),
        format!("fetchTree \"git+file://{path}?rev={one}\""),
        format!("fetchTree \"path:{path}/doc\""),
        format!("fetchTree {{ type = \"path\"; path = \"{path}/doc\"; }}"),
    ];
    let calls = calls.map(|call| about(&format!("builtins.{call}")));
    compare(&calls, false);
    compare(&calls, true);
    // With changes that are not committed.
    dir.write("repo/a", "new");
    dir.write("repo/tests/f", "f");
    dir.write("repo/unknown", "g");
    git(&repo, &["add", "tests"]);
    compare(&calls[..6], false);
}

#[test]
fn submodules() {
    if !have_nix() {
        return;
    }
    let dir = TempDir::new("submodules");
    for name in ["inner", "middle", "outer"] {
        dir.write(&format!("{name}/{name}.txt"), name);
        dir.write(&format!("{name}/left-out"), name);
        dir.write(&format!("{name}/.gitattributes"), "left-out export-ignore");
        git(&dir.0.join(name), &["init", "--quiet"]);
    }
    let (inner, middle, outer) = (dir.0.join("inner"), dir.0.join("middle"), dir.0.join("outer"));
    let commit = |repo: &Path| {
        git(repo, &["add", "."]);
        git(repo, &["commit", "--quiet", "-m", "one"]);
    };
    commit(&inner);
    git(&middle, &["submodule", "--quiet", "add", "../inner", "deep/inner"]);
    commit(&middle);
    let url = format!("file://{}", middle.display());
    git(&outer, &["submodule", "--quiet", "add", &url, "middle"]);
    commit(&outer);
    git(&outer, &["submodule", "--quiet", "update", "--init", "--recursive"]);
    let clone = dir.0.join("clone");
    git(&dir.0, &["clone", "--quiet", "outer", "clone"]);
    let out = Command::new("git").arg("-C").arg(&outer).args(["rev-parse", "HEAD"]).output().unwrap();
    let rev = String::from_utf8(out.stdout).unwrap().trim().to_owned();
    let (outer, clone) = (outer.display(), clone.display());
    let calls = [
        format!("fetchGit {{ url = {outer}; submodules = true; }}"),
        format!("fetchGit {{ url = {outer}; submodules = true; exportIgnore = true; }}"),
        format!("fetchGit {{ url = {outer}; submodules = true; rev = \"{rev}\"; }}"),
        format!("fetchGit {{ url = {outer}; submodules = true; rev = \"{rev}\"; exportIgnore = true; }}"),
        format!("fetchGit {{ url = {outer}; rev = \"{rev}\"; }}"),
        format!("fetchGit {{ url = {outer}; }}"),
        // Not checked out here.
        format!("fetchGit {{ url = {clone}; submodules = true; }}"),
        format!("fetchTree \"git+file://{outer}?submodules=1&rev={rev}\""),
    ];
    let calls = calls.map(|call| about(&format!("builtins.{call}")));
    compare(&calls, false);
    let each = |calls: &[String]| calls.iter().for_each(|call| compare(std::slice::from_ref(call), false));
    // On another commit, and then with changes.
    dir.write("outer/middle/more", "more");
    git(&dir.0.join("outer/middle"), &["add", "more"]);
    git(&dir.0.join("outer/middle"), &["commit", "--quiet", "-m", "two"]);
    each(&calls[..6]);
    dir.write("outer/middle/deep/inner/inner.txt", "changed");
    each(&calls[..6]);
}

#[test]
fn flakes() {
    if !have_nix() {
        return;
    }
    let dir = TempDir::new("flake");
    let (path, hash) = (dir.0.join("lib"), |path: &Path| {
        format!("sha256-{}", rhizo_core::base64::encode(&nar::hash_path(path).unwrap().0))
    });
    dir.write("lib/flake.nix", "{ outputs = { self }: { x = 1; s = self.narHash; }; }");
    dir.write("lib/sub/flake.nix", "{ outputs = { self }: { x = \"${self}\"; o = \"${self.outPath}\"; }; }");
    let lib = path.display();
    dir.write(
        "top/flake.nix",
        &format!(
            "{{ inputs.lib.url = \"path:{lib}\"; outputs = {{ self, lib }}: {{ y = lib.x + 1; i = self.inputs; }}; }}"
        ),
    );
    let top = dir.0.join("top");
    let (top_hash, lib_hash, top) = (hash(&top), hash(&path), top.display());
    let calls = [
        format!(
            "let f = builtins.getFlake \"path:{lib}\"; in [ f.x f.s f.outPath f._type (builtins.attrNames f) ]"
        ),
        format!("(builtins.getFlake \"{lib}\").x"),
        format!("(builtins.getFlake (toString {lib})).x"),
        format!("let f = builtins.getFlake \"path:{lib}?dir=sub\"; in [ f.x f.o ]"),
        format!("let f = builtins.getFlake \"path:{lib}?narHash={lib_hash}\"; in [ f.x f.s ]"),
        format!("let f = builtins.getFlake \"path:{lib}?narHash={top_hash}\"; in [ f.x f.s ]"),
        // Its input is not locked.
        format!("let f = builtins.getFlake \"path:{top}\"; in [ f.y f.i.lib.outPath ]"),
        format!("let f = builtins.getFlake \"path:{top}?narHash={top_hash}\"; in [ f.y ]"),
        format!("(builtins.getFlake \"path:{lib}/nothing\").x"),
        "builtins.getFlake 1".to_owned(),
    ];
    compare(&calls, false);
    compare(&calls, true);
}

#[test]
fn downloads() {
    if std::env::var("RHIZO_NETWORK").is_ok_and(|v| v == "0") {
        eprintln!("skipping: RHIZO_NETWORK=0");
        return;
    }
    if !have_nix() {
        return;
    }
    let url =
        "https://github.com/numtide/flake-utils/archive/11707dc2f618dd54ca8739b309ec4fc024de578b.tar.gz";
    let file = "https://raw.githubusercontent.com/numtide/flake-utils/11707dc2f618dd54ca8739b309ec4fc024de578b/LICENSE";
    let read = format!("builtins.hashString \"sha256\" (builtins.readFile (builtins.fetchurl \"{file}\"))");
    let cache = TempDir::new("cache");
    let sha256 = from_nix(&read, false, &cache.0).unwrap();
    let tarball = "l0b1kfk4bZ1hW4KMIx9HyPbbXdGNwqGtLHZfMGKzMxs=";
    let fetch = [
        format!("builtins.fetchTarball \"{url}\""),
        format!("builtins.fetchTarball {{ url = \"{url}\"; name = \"utils\"; }}"),
        format!("builtins.fetchTarball {{ url = \"{url}\"; sha256 = \"{tarball}\"; }}"),
        format!("builtins.fetchTarball {{ url = \"{url}\"; other = 1; }}"),
        format!("builtins.fetchurl \"{file}\""),
        format!("builtins.fetchurl {{ url = \"{file}\"; name = \"licence\"; }}"),
        format!("builtins.fetchurl {{ url = \"{file}\"; sha256 = \"{sha256}\"; }}"),
        format!("builtins.fetchurl {{ url = \"{file}\"; sha256 = \"\"; }}"),
        format!("(builtins.fetchTree {{ type = \"tarball\"; url = \"{url}\"; }}).outPath"),
        format!("(builtins.fetchTree {{ type = \"file\"; url = \"{file}\"; }}).outPath"),
        "(builtins.getFlake \"github:numtide/flake-utils/11707dc2f618dd54ca8739b309ec4fc024de578b\").lib.system.x86_64-linux".to_owned(),
    ];
    let shown = fetch.map(|call| {
        if call.starts_with('(') {
            return call;
        }
        format!("let p = {call}; in [ p (builtins.pathExists p) (builtins.hasContext p) ]")
    });
    compare(&shown, false);
    compare(&shown, true);
}

/// Archives of all kinds, with one directory at the top and with more.
#[test]
fn archives() {
    if !have_nix() {
        return;
    }
    let dir = TempDir::new("archives");
    dir.write("top/a", "a");
    dir.write("top/deep/run", "#!/bin/sh\n");
    fs::set_permissions(dir.0.join("top/deep/run"), fs::Permissions::from_mode(0o755)).unwrap();
    std::os::unix::fs::symlink("deep/run", dir.0.join("top/link")).unwrap();
    dir.write("more/b", "b");
    let mut calls = Vec::new();
    for (name, line) in [
        ("one.tar", "tar -cf one.tar top"),
        ("one.tar.gz", "tar -czf one.tar.gz top"),
        ("one.tar.xz", "tar -cJf one.tar.xz top"),
        ("one.tar.bz2", "tar -cjf one.tar.bz2 top"),
        ("one.zip", "zip -qry one.zip top"),
        ("bare.zip", "cd top; zip -qry ../bare.zip ."),
        ("two.zip", "zip -qry two.zip top more"),
        ("old.zip", "zip -qryX old.zip top"),
    ] {
        let made = Command::new("sh").current_dir(&dir.0).args(["-c", line]).output().unwrap();
        if !made.status.success() {
            eprintln!("skipping: cannot make {name}: {}", String::from_utf8_lossy(&made.stderr));
            continue;
        }
        let url = format!("file://{}", dir.0.join(name).display());
        calls.push(about(&format!("builtins.fetchTree {{ type = \"tarball\"; url = \"{url}\"; }}")));
        calls
            .push(format!("let s = builtins.fetchTarball \"{url}\"; in [ \"${{s}}\" (builtins.readDir s) ]"));
    }
    compare(&calls, false);
    for call in &calls {
        let found = ours(&format!("builtins.toJSON ({call})"), false).unwrap();
        assert!(found.contains("/nix/store/"), "{found}");
    }
}
