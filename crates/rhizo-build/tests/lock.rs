//! `flake.lock` files, compared byte for byte with those of `nix flake
//! lock`. Skips (and says so) without `nix`; `RHIZO_NETWORK=0` and
//! `RHIZO_PARITY_NIXPKGS=0` skip the one that locks nixpkgs.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use rhizo_build::installable::{self, Locking};
use rhizo_build::{BuildError, source};
use rhizo_eval::{Options, Update, input_path};

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> TempDir {
        let dir = std::env::temp_dir().join(format!("rhizo-lock-{name}-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        TempDir(dir.canonicalize().unwrap())
    }

    fn write(&self, path: &str, text: &str) {
        let path = self.0.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        // `@` is this directory.
        fs::write(path, text.replace('@', &format!("path:{}", self.0.display()))).unwrap();
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = rhizo_core::nar::remove_tree(&self.0);
    }
}

fn have_nix() -> bool {
    let ok = Command::new("nix").arg("--version").output().is_ok_and(|o| o.status.success());
    if !ok {
        eprintln!("skipping: nix not found");
    }
    ok
}

fn nix(args: &[&str], flake: &Path) -> Result<(), String> {
    let out = Command::new("nix")
        .args(["--extra-experimental-features", "nix-command flakes", "flake"])
        .args(args)
        .args((args[0] != "lock").then_some("--flake"))
        .arg(format!("path:{}", flake.display()))
        .output()
        .unwrap();
    if out.status.success() { Ok(()) } else { Err(String::from_utf8_lossy(&out.stderr).into_owned()) }
}

fn write_lock(flake: &Path, update: &Update, dry_run: bool) -> Result<Locking, BuildError> {
    installable::write_lock(&format!("path:{}", flake.display()), update, dry_run)
}

fn show(changes: &Locking) -> Vec<String> {
    let mark = |c: &rhizo_eval::Change| match (&c.before, &c.after) {
        (None, _) => '+',
        (_, None) => '-',
        _ => '~',
    };
    changes.changes.iter().map(|c| format!("{}{}", mark(c), c.input)).collect()
}

/// Why evaluation refuses the lock file, if it does.
fn refused(flake: &Path, sources: &Path) -> Option<String> {
    let flake = source::find(&format!("path:{}", flake.display()), sources).unwrap();
    let options = Options { pure: true, fetch: installable::fetcher(), ..Options::default() };
    rhizo_eval::run(options, |eval| match installable::flake_value(eval, &flake) {
        Err(e) if e.code == "eval.flake-lock" => Some(e.message),
        result => result.map(|_| None).map_err(|e| eval.explain(&e)).unwrap(),
    })
}

#[test]
fn lock_files_as_from_nix() {
    if !have_nix() {
        return;
    }
    let dir = TempDir::new("local");
    let plain = "outputs = _: { }; }";
    dir.write("leaf/flake.nix", "{ outputs = { self }: { }; }");
    dir.write("other/flake.nix", "{ outputs = { self }: { other = 1; }; }");
    dir.write("in-dir/deep/er/flake.nix", "{ outputs = { self }: { }; }");
    dir.write("data/file", "text");
    dir.write(
        "mid/flake.nix",
        &format!(
            r#"{{ inputs = {{ leaf.url = "@/leaf"; data = {{ url = "@/data"; flake = false; }};
                 again.follows = "leaf"; }}; {plain}"#
        ),
    );
    nix(&["lock"], &dir.0.join("mid")).unwrap();
    // It has no lock file of its own.
    dir.write(
        "top/flake.nix",
        &format!(
            r#"{{ inputs = {{ mid.url = "@/mid"; leaf.url = "@/leaf"; mid.inputs.leaf.follows = "leaf"; }}; {plain}"#
        ),
    );
    let (ours, theirs) = (dir.0.join("ours"), dir.0.join("theirs"));
    for to in ["ours", "theirs"] {
        dir.write(
            &format!("{to}/sub/flake.nix"),
            &format!(r#"{{ inputs.up.url = "path:../beside"; {plain}"#),
        );
        dir.write(
            &format!("{to}/beside/flake.nix"),
            &format!(r#"{{ inputs.leaf.url = "@/leaf"; inputs.sub.url = "path:./in"; {plain}"#),
        );
        dir.write(&format!("{to}/beside/in/flake.nix"), &format!("{{ {plain}"));
    }

    let mid = r#"mid.url = "@/mid";"#;
    // Each starts with the lock file of the one before.
    for (inputs, update, changes, why) in [
        ("", "", "", ""),
        (r#"leaf.url = "@/leaf";"#, "", "+leaf", "input 'leaf' is not in flake.lock"),
        (r#"leaf.url = "@/leaf";"#, "", "", ""),
        (r#"leaf = { type = "path"; path = "LEAF"; };"#, "", "", ""),
        (r#"leaf = { url = "@/leaf"; flake = false; };"#, "", "", ""),
        (mid, "", "-leaf +mid +mid/again +mid/data +mid/leaf", "input 'leaf' is not in flake.nix"),
        (
            &*format!(r#"{mid} mid.inputs.leaf.url = "@/other";"#),
            "",
            "~mid/leaf",
            "input 'mid/leaf' is @/other, but in flake.lock it is @/leaf",
        ),
        (
            &*format!(r#"{mid} mid.inputs.leaf.follows = "other"; other.url = "@/other";"#),
            "",
            "~mid/leaf +other",
            "input 'mid/leaf' follows 'other', but in flake.lock it is @/other",
        ),
        // Nobody says that any more, so `mid` has to be asked.
        (
            &*format!(r#"{mid} other.url = "@/other";"#),
            "",
            "~mid/leaf",
            "input 'mid/leaf' is @/leaf, but in flake.lock it follows 'other'",
        ),
        (
            &*format!(r#"{mid} other.follows = "mid/leaf"; mid.inputs.nothing.follows = "other";"#),
            "",
            "~other",
            "input 'other' follows 'mid/leaf', but in flake.lock it is @/other",
        ),
        (
            r#"top.url = "@/top"; other.url = "@/other"; top.inputs.mid.inputs.data.follows = "other";"#,
            "",
            "-mid -mid/again -mid/data -mid/leaf ~other +top +top/leaf +top/mid +top/mid/again +top/mid/data +top/mid/leaf",
            "input 'mid' is not in flake.nix",
        ),
        // Nix doesn't notice that nobody says that any more.
        (r#"top.url = "@/top"; other.url = "@/other";"#, "", "", ""),
        (r#"top.url = "@/top"; other.url = "@/other";"#, "top/mid", "~top/mid/data", ""),
        (r#"top.url = "@/top"; other.url = "@/other";"#, "top other", "", ""),
        (
            r#"sub.url = "path:./sub"; deep.url = "@/in-dir?dir=deep/er";"#,
            "",
            "+deep -other +sub +sub/up +sub/up/leaf +sub/up/sub -top -top/leaf -top/mid -top/mid/again -top/mid/data -top/mid/leaf",
            "input 'deep' is not in flake.lock",
        ),
        (
            r#"sub.url = ./sub; deep.url = "@/in-dir?dir=deep/er";"#,
            "",
            "~sub",
            "input 'sub' is path:sub, but",
        ),
        (
            r#"sub.url = "path:./sub"; sub.inputs.up.url = "path:./beside/in";"#,
            "",
            "-deep ~sub ~sub/up -sub/up/leaf -sub/up/sub",
            "input 'deep' is not in flake.nix",
        ),
        ("", "", "-sub -sub/up", "input 'sub' is not in flake.nix"),
    ] {
        let path = |text: &str| text.replace('@', &format!("path:{}", dir.0.display()));
        let inputs = inputs.replace("LEAF", &dir.0.join("leaf").display().to_string());
        for to in ["ours", "theirs"] {
            dir.write(&format!("{to}/flake.nix"), &format!("{{ inputs = {{ {inputs} }}; {plain}"));
        }
        let names: Vec<&str> = update.split_whitespace().collect();
        if names.is_empty() {
            nix(&["lock"], &theirs).unwrap();
        } else {
            nix(&[&["update"], &names[..]].concat(), &theirs).unwrap();
        }
        match (refused(&ours, &dir.0.join("sources")), why) {
            (None, "") => {}
            (Some(message), why) if !why.is_empty() && message.starts_with(&path(why)) => {}
            (got, _) => panic!("{inputs}: {got:?} instead of {why:?}"),
        }
        let update = Update { all: false, inputs: names.iter().copied().map(input_path).collect() };
        let done = write_lock(&ours, &update, false).unwrap_or_else(|e| panic!("{inputs}: {e}"));
        let read = |dir: &Path| fs::read_to_string(dir.join("flake.lock")).unwrap_or_default();
        assert_eq!(read(&ours), read(&theirs), "{inputs}");
        assert_eq!(show(&done).join(" "), changes, "{inputs}");
        assert!(!write_lock(&ours, &Update::default(), true).unwrap().changed, "{inputs}");
        assert_eq!(refused(&ours, &dir.0.join("sources")), None, "{inputs}");
    }

    // What Nix refuses too.
    for (inputs, message) in [
        (r#"a.follows = "b"; b.follows = "a";"#, "cycle"),
        (r#"leaf = { url = "@/leaf"; follows = "b"; };"#, "both a reference and 'follows'"),
        (r#"leaf.rev = "x";"#, "but no 'type'"),
        (r#"mid.url = "@/mid"; mid.inputs.self.url = "@/leaf";"#, "'self' cannot be"),
        (r#"me.url = "@/ours";"#, "is an input of itself"),
        (r#"none.url = "@/none";"#, "input 'none'"),
    ] {
        dir.write("ours/flake.nix", &format!("{{ inputs = {{ {inputs} }}; {plain}"));
        dir.write(
            "theirs/flake.nix",
            &format!("{{ inputs = {{ {} }}; {plain}", inputs.replace("ours", "theirs")),
        );
        let e = write_lock(&ours, &Update::default(), true).err().unwrap_or_else(|| panic!("{inputs}"));
        assert!(e.to_string().contains(message), "{inputs}: {e}");
        nix(&["lock"], &theirs).unwrap_err();
    }
}

#[test]
fn nixpkgs_is_locked_as_by_nix() {
    if ["RHIZO_NETWORK", "RHIZO_PARITY_NIXPKGS"].iter().any(|k| std::env::var(k).as_deref() == Ok("0")) {
        return eprintln!("skipping: RHIZO_NETWORK=0 or RHIZO_PARITY_NIXPKGS=0");
    }
    if !have_nix() {
        return;
    }
    let dir = TempDir::new("nixpkgs");
    for to in ["ours", "theirs"] {
        dir.write(&format!("{to}/flake.nix"), "{ outputs = { self, nixpkgs }: { }; }");
    }
    nix(&["lock"], &dir.0.join("theirs")).unwrap();
    write_lock(&dir.0.join("ours"), &Update::default(), false).unwrap();
    let read = |to: &str| fs::read_to_string(dir.0.join(to).join("flake.lock")).unwrap();
    assert_eq!(read("ours"), read("theirs"));
}

/// Files that Git doesn't know are not part of a flake.
#[test]
fn new_lock_files_are_known_to_git() {
    let git = |dir: &Path, args: &[&str]| {
        let out = Command::new("git").arg("-C").arg(dir).args(args).output();
        out.ok().filter(|o| o.status.success()).map(|o| String::from_utf8(o.stdout).unwrap())
    };
    if git(Path::new("/"), &["--version"]).is_none() {
        return eprintln!("skipping: git not found");
    }
    let dir = TempDir::new("git");
    dir.write("leaf/flake.nix", "{ outputs = { self }: { }; }");
    dir.write("repo/flake.nix", "{ inputs.leaf.url = \"@/leaf\"; outputs = _: { }; }");
    let repo = dir.0.join("repo");
    git(&repo, &["init", "--quiet"]).unwrap();
    git(&repo, &["add", "."]).unwrap();
    let reference = repo.display().to_string();
    assert!(installable::write_lock(&reference, &Update::default(), true).unwrap().changed);
    assert!(!repo.join("flake.lock").exists());
    installable::write_lock(&reference, &Update::default(), false).unwrap();
    assert_eq!(git(&repo, &["status", "--porcelain"]).unwrap(), " A flake.lock\nA  flake.nix\n");
    assert!(!installable::write_lock(&reference, &Update::default(), true).unwrap().changed);
}

/// An input's own flake says that it comes with submodules.
#[test]
fn inputs_with_submodules() {
    if !have_nix() {
        return;
    }
    let dir = TempDir::new("submodules");
    let git = |repo: &str, args: &[&str]| {
        let mut git = Command::new("git");
        git.args([
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@localhost",
            "-c",
            "protocol.file.allow=always",
        ]);
        let out = git.arg("-C").arg(dir.0.join(repo)).args(args).output().unwrap();
        assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
    };
    dir.write("inner/file", "inner");
    dir.write("with/flake.nix", "{ inputs.self.submodules = true; outputs = _: { }; }");
    dir.write("without/flake.nix", "{ inputs.self.submodules = false; outputs = _: { }; }");
    for repo in ["inner", "with", "without"] {
        git(repo, &["init", "--quiet"]);
        if repo != "inner" {
            let url = format!("file://{}", dir.0.join("inner").display());
            git(repo, &["submodule", "--quiet", "add", &url, "inner"]);
        }
        git(repo, &["add", "."]);
        git(repo, &["commit", "--quiet", "-m", "one"]);
    }
    for to in ["ours", "theirs"] {
        // Not one repository in two ways: Nix mixes up their hashes.
        let inputs = "a.url = \"git+file://ROOT/with\"; b.url = \"git+file://ROOT/without\";";
        let inputs = inputs.replace("ROOT", &dir.0.display().to_string());
        dir.write(&format!("{to}/flake.nix"), &format!("{{ inputs = {{ {inputs} }}; outputs = _: {{ }}; }}"));
    }
    let (ours, theirs) = (dir.0.join("ours"), dir.0.join("theirs"));
    write_lock(&ours, &Update::default(), false).unwrap();
    nix(&["lock"], &theirs).unwrap();
    let read = |dir: &Path| fs::read_to_string(dir.join("flake.lock")).unwrap();
    assert_eq!(read(&ours), read(&theirs));
    assert!(read(&ours).contains("\"submodules\": true"));
}
