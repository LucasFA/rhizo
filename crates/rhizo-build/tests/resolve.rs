//! What flake references mean now, compared with `nix flake metadata`. Skips
//! (and says so) without `nix`; `RHIZO_NETWORK=0` skips the ones that download.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use rhizo_build::resolve::{self, Registries};
use rhizo_core::flake_ref::{self, Attrs};
use rhizo_core::json::{self, Json};
use rhizo_core::nar;

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> TempDir {
        let dir = std::env::temp_dir().join(format!("rhizo-resolve-{name}-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        TempDir(dir.canonicalize().unwrap())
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

fn is_old_nix() -> bool {
    let out = Command::new("nix").arg("--version").output().unwrap().stdout;
    let version = String::from_utf8(out).unwrap().split(' ').next_back().unwrap().to_owned();
    let mut parts = version.split('.').map(|n| n.parse::<u32>().unwrap_or(0));
    (parts.next(), parts.next()) < (Some(2), Some(36))
}

/// The locked reference from Nix, or `None` if it refuses.
fn from_nix(reference: &str) -> Option<Attrs> {
    // If a server refuses for now, Nix waits for as long as that says.
    let out = Command::new("timeout")
        .args(["60", "nix", "--extra-experimental-features", "nix-command flakes", "flake", "prefetch"])
        .args(["--json", "--refresh", "--", reference])
        .output()
        .unwrap();
    assert_ne!(out.status.code(), Some(124), "nix hangs at {reference}");
    if !out.status.success() {
        return None;
    }
    let json = json::parse(std::str::from_utf8(&out.stdout).unwrap()).ok()?;
    let mut locked = json.get("locked")?.as_object()?.clone();
    locked.remove("__final");
    locked.insert("narHash".into(), json.get("hash")?.clone());
    Some(locked)
}

fn compare(references: &[String], dir: &Path) {
    std::thread::scope(|s| {
        for (i, reference) in references.iter().enumerate() {
            s.spawn(move || {
                let attrs = flake_ref::parse(reference, true).unwrap();
                let dir = dir.join(i.to_string());
                match (from_nix(reference), resolve::lock(&attrs, Registries::All, &dir)) {
                    (Some(mut nix), Ok(ours)) => {
                        // Before Nix 2.36, that was the default branch.
                        if ours.locked.get("ref").and_then(Json::as_str) == Some("HEAD") && is_old_nix() {
                            nix.insert("ref".into(), ours.locked["ref"].clone());
                        }
                        let (nix, locked) =
                            (Json::Object(nix).dump(), Json::Object(ours.locked.clone()).dump());
                        assert_eq!(locked, nix, "{reference}");
                        let hash = rhizo_core::base64::encode(&nar::hash_path(&ours.path).unwrap().0);
                        assert_eq!(ours.locked["narHash"].as_str(), Some(&*format!("sha256-{hash}")));
                        // The second time from its cache.
                        assert_eq!(
                            resolve::lock(&attrs, Registries::All, &dir).unwrap(),
                            ours,
                            "{reference}"
                        );
                    }
                    (None, Err(_)) if reference.contains("no-such") => {}
                    (nix, ours) => panic!("{reference}: nix has {nix:?}, we have {ours:?}"),
                }
            });
        }
    });
}

#[test]
fn local_repositories_as_in_nix() {
    if !have_nix() {
        return;
    }
    let dir = TempDir::new("local");
    let repo = dir.0.join("repo");
    fs::create_dir(&repo).unwrap();
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .args(["-c", "user.name=test", "-c", "user.email=test@localhost", "-C"])
            .arg(&repo)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_COMMITTER_DATE", "2001-02-03T04:05:06Z")
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    git(&["init", "--quiet", "--initial-branch=trunk"]);
    let commit = |text: &str| {
        fs::write(repo.join("flake.nix"), format!("{{ outputs = _: {{ }}; description = \"{text}\"; }}"))
            .unwrap();
        git(&["add", "."]);
        git(&["commit", "--quiet", "-m", text]);
    };
    commit("one");
    git(&["tag", "light"]);
    git(&["tag", "-a", "annotated", "-m", "a tag"]);
    let first = git(&["rev-parse", "HEAD"]);
    commit("two");
    git(&["branch", "side/way"]);
    commit("three");
    let bare = dir.0.join("bare.git");
    git(&["clone", "--quiet", "--bare", ".", bare.to_str().unwrap()]);

    let mut references = Vec::new();
    for query in [
        "ref=trunk".to_owned(),
        "ref=side/way".into(),
        "ref=refs/tags/light".into(),
        "ref=refs/tags/annotated".into(),
        "ref=refs/heads/trunk&shallow=1".into(),
        "ref=no-such-branch".into(),
        "ref=HEAD".into(),
        format!("ref=trunk&rev={first}"),
        format!("rev={first}"),
        String::new(),
    ] {
        references.push(format!("git+file://{}?{query}", repo.display()));
        references.push(format!("git+file://{}?{query}", bare.display()));
    }
    references.push(format!("path:{}", bare.join("hooks").display()));
    fs::write(bare.join("hooks/flake.nix"), "{ outputs = _: { }; }").unwrap();
    compare(&references, &dir.0.join("sources"));
}

#[test]
#[ignore = "gitlab.com refuses many who ask, for an hour"]
fn asks_gitlab_as_nix_does() {
    if have_nix() {
        compare(&["gitlab:rycee/nmd".to_owned()], &TempDir::new("gitlab").0);
    }
}

#[test]
fn downloads_as_in_nix() {
    if std::env::var("RHIZO_NETWORK").as_deref() == Ok("0") {
        return eprintln!("skipping: RHIZO_NETWORK=0");
    }
    if !have_nix() {
        return;
    }
    let dir = TempDir::new("network");
    // Nix asks GitHub's API about branches, which soon has enough of that.
    // gitlab.com may tell an address to come back in an hour, and Nix waits.
    let references = [
        "github:numtide/flake-utils/11707dc2f618dd54ca8739b309ec4fc024de578b",
        "git+https://github.com/numtide/flake-utils",
        "git+https://github.com/numtide/flake-utils?ref=refs/tags/v1.0.0",
        "https://github.com/numtide/flake-utils/archive/refs/tags/v1.0.0.tar.gz",
        "gitlab:debian/alabaster?host=salsa.debian.org",
    ];
    compare(&references.map(str::to_owned), &dir.0);

    let lock =
        |r: &str| resolve::lock(&flake_ref::parse(r, true).unwrap(), Registries::All, &dir.0).unwrap().locked;
    let (github, git) =
        (lock("github:numtide/flake-utils"), lock("git+https://github.com/numtide/flake-utils"));
    assert_eq!((&github["rev"], &github["narHash"]), (&git["rev"], &git["narHash"]));
    assert_eq!(
        lock("github:numtide/flake-utils/v1.0.0")["rev"].as_str(),
        lock(references[2])["rev"].as_str()
    );
}
