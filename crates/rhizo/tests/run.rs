//! `rhizo run` and `rhizo shell`, compared with `nix run` and `nix shell`, and
//! where there is no Nix. Skips (and says so) without `nix`, `bwrap` or the
//! network (`RHIZO_NETWORK=0` skips on purpose).

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const RHIZO: &str = env!("CARGO_BIN_EXE_rhizo");

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = rhizo_core::nar::remove_tree(&self.0);
    }
}

fn works(command: &str) -> bool {
    let ok = Command::new(command).arg("--version").output().is_ok_and(|o| o.status.success());
    if !ok {
        eprintln!("skipping: {command} not found");
    }
    ok
}

/// `$0`, so that it shows which file ran.
const FLAKE: &str = r#"{
  inputs.nixpkgs.url = "NIXPKGS";
  outputs = { self, nixpkgs }: let
    pkgs = nixpkgs.legacyPackages.SYSTEM;
    make = name: programs: attrs: pkgs.runCommandLocal name attrs ''
      mkdir -p $out/bin
      for program in ${toString programs}; do
        echo '#!/bin/sh
          echo "$0 $# $*"; exit 3' > $out/bin/$program
        chmod +x $out/bin/$program
      done
      ${attrs.more or ""}
    '';
    one = make "one-1.0" [ "one" ] { };
  in {
    packages.SYSTEM = {
      default = one;
      named = make "named" [ "main" "named" ] { meta.mainProgram = "main"; };
      pname = make "other" [ "short" "other" ] { pname = "short"; version = "2"; };
      parsed = make "with-dash-2-rc1" [ "with-dash" ] { };
      propagates = make "propagates" [ "propagates" ] {
        more = "mkdir $out/nix-support; echo ${one} > $out/nix-support/propagated-user-env-packages";
      };
      lacks = make "lacks" [ "b" "a" ] { };
      shadowed = one;
    };
    apps.SYSTEM = {
      app = { type = "app"; program = "${one}/bin/one"; };
      script = { type = "app"; program = "${./script}"; };
      shadowed = { type = "app"; program = "${./script}"; };
      wrong = { type = "program"; program = "${one}/bin/one"; };
    };
  };
}"#;

#[test]
fn runs_what_nix_runs() {
    if std::env::var("RHIZO_NETWORK").as_deref() == Ok("0") {
        return eprintln!("skipping: RHIZO_NETWORK=0");
    }
    if !works("nix") || (std::env::var_os("RHIZO_BWRAP").is_none() && !works("bwrap")) {
        return;
    }
    let dir = std::env::temp_dir().join(format!("rhizo-run-{}", std::process::id()));
    fs::create_dir_all(dir.join("flake")).unwrap();
    let dir = TempDir(dir.canonicalize().unwrap());
    let here = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let lock = fs::read_to_string(here.join("flake.lock")).unwrap();
    let lock = rhizo_core::json::parse(&lock).unwrap();
    let rev = ["nodes", "nixpkgs", "locked", "rev"].iter().fold(&lock, |v, k| v.get(k).unwrap());
    let nixpkgs = format!("github:NixOS/nixpkgs/{}", rev.as_str().unwrap());
    let system = Command::new("nix").args(["config", "show", "system"]).output().unwrap().stdout;
    let system = String::from_utf8(system).unwrap();
    let flake = FLAKE.replace("NIXPKGS", &nixpkgs).replace("SYSTEM", system.trim());
    fs::write(dir.0.join("flake/flake.nix"), flake).unwrap();
    let script = dir.0.join("flake/script");
    fs::write(&script, "#!/bin/sh\necho \"$0 $*\"\n").unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    let flake = format!("path:{}", dir.0.join("flake").display());

    let run = |command: &mut Command| -> (Option<i32>, String, String) {
        let Output { status, stdout, stderr } = command.output().unwrap();
        let text = |bytes| String::from_utf8_lossy(bytes).into_owned();
        (status.code(), text(&stdout), text(&stderr))
    };
    let rhizo = |args: &[&str]| {
        let root = format!("--store-root={}", dir.0.join("root").display());
        run(Command::new(RHIZO).arg(args[0]).arg(root).args(&args[1..]))
    };
    let nix = |args: &[&str]| run(Command::new("nix").args(args));

    let locked = run(Command::new(RHIZO).args(["flake", "lock"]).arg(dir.0.join("flake")));
    assert_eq!(locked.0, Some(0), "{locked:?}");
    let first = rhizo(&["shell", &flake, "--", "true"]);
    assert_eq!(first.0, Some(0), "{first:?}");
    for attr in ["", "#named", "#pname", "#parsed", "#propagates", "#app", "#script", "#shadowed"] {
        let installable = format!("{flake}{attr}");
        let ours = rhizo(&["run", &installable, "--", "--json", "a b"]);
        let theirs = nix(&["run", &installable, "--", "--json", "a b"]);
        assert_eq!((ours.0, &ours.1), (theirs.0, &theirs.1), "{attr}: {}{}", ours.2, theirs.2);
        assert!(ours.1.contains("--json a b"), "{attr}: {ours:?}");
    }
    for attr in ["#wrong", "#none"] {
        let ours = rhizo(&["run", &format!("{flake}{attr}")]);
        assert_eq!((ours.0, &*ours.1), (Some(1), ""), "{attr}: {}", ours.2);
    }
    let ours = rhizo(&["run", &format!("{flake}#lacks")]);
    assert_eq!((ours.0, &*ours.1), (Some(1), ""), "{}", ours.2);
    assert!(ours.2.contains("there is no program lacks, but there are a, b"), "{}", ours.2);
    // A shell has the programs of all, and what they propagate.
    let (named, more) = (format!("{flake}#named"), format!("{flake}#propagates"));
    let line = ["--", "sh", "-c", "command -v main propagates; command -v one || echo none"];
    let ours = rhizo(&[&["shell", &named, &more][..], &line].concat());
    assert_eq!((ours.0, ours.1.lines().count()), (Some(0), 3), "{ours:?}");
    assert!(ours.1.contains("-one-1.0/bin/one"), "{ours:?}");
}
