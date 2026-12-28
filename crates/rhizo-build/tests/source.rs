//! Sources of locked flake inputs, checked against the hashes that Nix gave
//! them. `RHIZO_NETWORK=0` skips the ones that download.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use rhizo_build::source;
use rhizo_core::flake_ref::Attrs;
use rhizo_core::json::{self, Json};
use rhizo_core::{flake_lock, nar};

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> TempDir {
        let dir = std::env::temp_dir().join(format!("rhizo-source-{name}-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        TempDir(dir.canonicalize().unwrap())
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = nar::remove_tree(&self.0);
    }
}

fn attrs(text: &str) -> Attrs {
    json::parse(text).unwrap().as_object().unwrap().clone()
}

#[test]
fn downloads_have_the_locked_hash() {
    if std::env::var("RHIZO_NETWORK").as_deref() == Ok("0") {
        return eprintln!("skipping: RHIZO_NETWORK=0");
    }
    // Neither it nor the network is there when Nix builds rhizo.
    if Command::new("git").arg("--version").output().is_err() {
        return eprintln!("skipping: git not found");
    }
    let dir = TempDir::new("download");
    // As in the lock files of many flakes.
    let github = r#"{ "type": "github", "owner": "numtide", "repo": "flake-utils",
        "rev": "11707dc2f618dd54ca8739b309ec4fc024de578b",
        "narHash": "sha256-l0KFg5HjrsfsO/JpG+r7fRrqm12kzFHyUHqHCVpMMbI=" }"#;
    let tarball = r#"{ "type": "tarball",
        "url": "https://github.com/numtide/flake-utils/archive/11707dc2f618dd54ca8739b309ec4fc024de578b.tar.gz",
        "narHash": "sha256-l0KFg5HjrsfsO/JpG+r7fRrqm12kzFHyUHqHCVpMMbI=" }"#;
    let git = r#"{ "type": "git", "url": "https://github.com/numtide/flake-utils", "ref": "refs/heads/main",
        "rev": "11707dc2f618dd54ca8739b309ec4fc024de578b",
        "narHash": "sha256-l0KFg5HjrsfsO/JpG+r7fRrqm12kzFHyUHqHCVpMMbI=" }"#;
    std::thread::scope(|s| {
        for (name, locked) in [("github", github), ("tarball", tarball), ("git", git)] {
            let dir = dir.0.join(name);
            s.spawn(move || {
                let locked = attrs(locked);
                let path = source::fetch(&locked, &dir).unwrap();
                assert_eq!(path, dir.join(flake_lock::store_path(&locked).unwrap().base_name()));
                assert!(path.join("flake.nix").is_file());
                // Nothing else is left behind, and it isn't fetched twice.
                assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
                assert_eq!(source::fetch(&locked, &dir).unwrap(), path);
            });
        }
    });
    let mut wrong = attrs(github);
    wrong
        .insert("narHash".into(), Json::String("sha256-AAAAg5HjrsfsO/JpG+r7fRrqm12kzFHyUHqHCVpMMbI=".into()));
    let dir = dir.0.join("wrong");
    let e = source::fetch(&wrong, &dir).unwrap_err().to_string();
    assert!(e.contains("its NAR hash is sha256-l0KFg5HjrsfsO/JpG+r7fRrqm12kzFHyUHqHCVpMMbI="), "{e}");
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(["-c", "user.name=test", "-c", "user.email=test@localhost", "-C"])
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

#[test]
fn git_commits_are_as_in_nix() {
    if !Command::new("nix").arg("--version").output().is_ok_and(|o| o.status.success()) {
        return eprintln!("skipping: nix not found");
    }
    let dir = TempDir::new("git");
    let repo = dir.0.join("repo");
    fs::create_dir_all(repo.join("sub/deep")).unwrap();
    git(&repo, &["init", "--quiet", "--initial-branch=main"]);
    for (path, text) in [
        ("flake.nix", "{ outputs = _: { }; }"),
        // These change what `git archive` and `git checkout` give.
        (".gitattributes", "hidden export-ignore\ncrlf text eol=crlf\nversion export-subst\n"),
        ("hidden", "hidden"),
        ("crlf", "one\ntwo\n"),
        ("version", "$Format:%H$\n"),
        ("sub/deep/ünï code", "name"),
        ("sub/run", "#!/bin/sh\n"),
        ("empty", ""),
    ] {
        fs::write(repo.join(path), text).unwrap();
    }
    fs::set_permissions(repo.join("sub/run"), std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    std::os::unix::fs::symlink("run", repo.join("sub/link")).unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "--quiet", "-m", "one"]);
    let first = git(&repo, &["rev-parse", "HEAD"]);
    fs::write(repo.join("later"), "").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "--quiet", "-m", "two"]);

    let url = format!("git+file://{}?ref=main&rev={first}", repo.display());
    let out = Command::new("nix")
        .args(["--extra-experimental-features", "nix-command flakes", "flake", "metadata", "--json", &url])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let metadata = json::parse(&String::from_utf8(out.stdout).unwrap()).unwrap();
    let locked = metadata.get("locked").and_then(Json::as_object).unwrap();
    let path = source::fetch(locked, &dir.0.join("sources")).unwrap();
    assert!(path.join("sub/deep/ünï code").is_file() && !path.join("later").exists());
}
