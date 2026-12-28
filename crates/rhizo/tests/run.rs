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

const SHELLS: &str = r#"{
  inputs.nixpkgs.url = "NIXPKGS";
  outputs = { self, nixpkgs }: let
    pkgs = nixpkgs.legacyPackages.SYSTEM;
    # All that Bash knows, just before the command starts.
    shellHook = "declare -p; declare -f";
  in {
    devShells.SYSTEM = {
      default = pkgs.mkShell {
        inherit shellHook;
        packages = [ pkgs.jq pkgs.zlib ];
        QUOTES = "a 'b' \"c\"\n\\d \${x} `y`";
        EMPTY = "";
      };
      structured = pkgs.stdenvNoCC.mkDerivation {
        inherit shellHook;
        name = "structured";
        __structuredAttrs = true;
        outputs = [ "out" "dev" ];
        nativeBuildInputs = [ pkgs.jq ];
        list = [ "a b" "c" ];
        none = [ ];
        set.x = "1";
        env.EXPORTED = "e";
        outputChecks.out.allowedReferences = [ ];
      };
      # Without stdenv, and with a hash that the environment doesn't have.
      plain = derivation {
        inherit shellHook;
        name = "plain";
        outputs = [ "out" ];
        XDG_DATA_DIRS = "/x"; # Nix has those from outside twice without this.
        system = "SYSTEM";
        builder = "${pkgs.bash}/bin/bash";
        PATH = "${pkgs.coreutils}/bin";
        outputHash = pkgs.lib.fakeHash;
      };
      other = derivation { name = "other"; system = "SYSTEM"; builder = "/bin/sh"; };
    };
    packages.SYSTEM.package = pkgs.stdenvNoCC.mkDerivation { name = "package"; inherit shellHook; };
  };
}"#;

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

/// A directory with a locked `flake`, or `None` if there is nothing to test it
/// with.
fn setup(name: &str, flake: &str) -> Option<TempDir> {
    if std::env::var("RHIZO_NETWORK").as_deref() == Ok("0") {
        eprintln!("skipping: RHIZO_NETWORK=0");
        return None;
    }
    if !works("nix") || (std::env::var_os("RHIZO_BWRAP").is_none() && !works("bwrap")) {
        return None;
    }
    let dir = std::env::temp_dir().join(format!("rhizo-{name}-{}", std::process::id()));
    fs::create_dir_all(dir.join("flake")).unwrap();
    let dir = TempDir(dir.canonicalize().unwrap());
    let here = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let lock = fs::read_to_string(here.join("flake.lock")).unwrap();
    let lock = rhizo_core::json::parse(&lock).unwrap();
    let rev = ["nodes", "nixpkgs", "locked", "rev"].iter().fold(&lock, |v, k| v.get(k).unwrap());
    let nixpkgs = format!("github:NixOS/nixpkgs/{}", rev.as_str().unwrap());
    let system = Command::new("nix").args(["config", "show", "system"]).output().unwrap().stdout;
    let system = String::from_utf8(system).unwrap();
    let flake = flake.replace("NIXPKGS", &nixpkgs).replace("SYSTEM", system.trim());
    fs::write(dir.0.join("flake/flake.nix"), flake).unwrap();
    let locked = run(Command::new(RHIZO).args(["flake", "lock"]).arg(dir.0.join("flake")));
    assert_eq!(locked.0, Some(0), "{locked:?}");
    Some(dir)
}

fn run(command: &mut Command) -> (Option<i32>, String, String) {
    let Output { status, stdout, stderr } = command.output().unwrap();
    let text = |bytes| String::from_utf8_lossy(bytes).into_owned();
    (status.code(), text(&stdout), text(&stderr))
}

/// What `declare -p` and `declare -f` print, without what differs each time.
fn environment(printed: &str) -> Vec<String> {
    let differs = |name: &str| {
        let names =
            ["LINENO", "NIX_GCROOT", "OLDPWD", "PIPESTATUS", "PPID", "RANDOM", "SECONDS", "SRANDOM", "_"];
        ["BASH", "COMP_", "EPOCH", "NIX_ATTRS_", "outputHash", "__rhizo_", "nix_saved_"]
            .iter()
            .any(|p| name.starts_with(p))
            || names.contains(&name)
    };
    let top = printed.split("NIX_BUILD_TOP=\"").nth(1).and_then(|rest| rest.split('"').next()).unwrap();
    let mut lines = Vec::new();
    for line in printed.replace(top, "TOP").lines() {
        let name = line.strip_prefix("declare -").and_then(|l| l.split([' ', '=']).nth(1));
        if name.is_some_and(differs) {
            continue;
        }
        // The hash of an output, which isn't the same.
        lines.push(match line.split_once("-frandom-seed=") {
            Some((before, after)) => format!("{before}{}", &after[10..]),
            None => line.to_owned(),
        });
    }
    lines
}

#[test]
fn develops_as_nix_does() {
    let Some(dir) = setup("develop", SHELLS) else { return };
    let flake = format!("path:{}", dir.0.join("flake").display());
    let root = format!("--store-root={}", dir.0.join("root").display());
    for attr in ["", "#structured", "#plain", "#package"] {
        let installable = format!("{flake}{attr}");
        let line = ["sh", "-c", "exit 3"];
        let in_rhizo = || {
            let mut command = Command::new(RHIZO);
            run(command.current_dir(&dir.0).args(["develop", &root, &installable, "--"]).args(line))
        };
        let mut nix = Command::new("nix");
        nix.current_dir(&dir.0).args(["develop", &installable, "-c"]).args(line);
        let (theirs, ours) = std::thread::scope(|s| {
            let ours = s.spawn(in_rhizo);
            (run(&mut nix), ours.join().unwrap())
        });
        assert_eq!((ours.0, theirs.0), (Some(3), Some(3)), "{attr}: {}{}", ours.2, theirs.2);
        let (ours, theirs) = (environment(&ours.1), environment(&theirs.1));
        assert!(ours.contains(&"declare -x IN_NIX_SHELL=\"impure\"".to_owned()), "{attr}: {ours:#?}");
        let only =
            |a: &[String], b: &[String]| a.iter().filter(|l| !b.contains(l)).cloned().collect::<Vec<_>>();
        assert_eq!((only(&ours, &theirs), only(&theirs, &ours)), (vec![], vec![]), "{attr}: ours, Nix's");
        assert_eq!(ours, theirs, "{attr}");
    }
    // The files with structured attributes are there, and can be read.
    let line = [
        ". $NIX_ATTRS_SH_FILE; echo ${list[1]} ${outputs[dev]}; jq -r '.set.x, .list[0]' $NIX_ATTRS_JSON_FILE",
    ];
    let installable = format!("{flake}#structured");
    let ours = run(Command::new(RHIZO)
        .current_dir(&dir.0)
        .args(["develop", &root, &installable, "--", "bash", "-c"])
        .args(line));
    let printed: Vec<_> = ours.1.lines().rev().take(3).collect();
    assert_eq!(printed, ["a b", "1", &format!("c {}/outputs/dev", dir.0.display())], "{}", ours.2);
    let other = run(Command::new(RHIZO).args(["develop", &root, &format!("{flake}#other"), "--", "true"]));
    assert!(other.0 == Some(1) && other.2.contains("not with '/bin/sh'"), "{other:?}");
}

#[test]
fn runs_what_nix_runs() {
    let Some(dir) = setup("run", FLAKE) else { return };
    let script = dir.0.join("flake/script");
    fs::write(&script, "#!/bin/sh\necho \"$0 $*\"\n").unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    let flake = format!("path:{}", dir.0.join("flake").display());

    let rhizo = |args: &[&str]| {
        let root = format!("--store-root={}", dir.0.join("root").display());
        run(Command::new(RHIZO).arg(args[0]).arg(root).args(&args[1..]))
    };
    let nix = |args: &[&str]| run(Command::new("nix").args(args));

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
