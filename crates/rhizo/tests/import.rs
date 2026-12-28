//! Import from derivation: what an evaluation needs is built by rhizo, and
//! the values are those of `nix eval`. Skips (and says so) without `nix` or
//! `bwrap`.

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};

use rhizo_core::json::{self, Json};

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

const FLAKE: &str = r#"{ outputs = { self }: let
    drv = name: script: extra: derivation ({
      name = "ID-${name}"; system = "SYSTEM"; builder = "/bin/sh"; args = [ "-c" script ];
    } // extra);
    data = drv "data" ''echo "data of ID" > $out'' { };
    made = drv "made" ''
      while read -r l; do echo "$l"; done < $files/one.nix > $out
    '' { files = ./files; };
    # It refers to `data`, and to itself.
    refers = drv "refers" ''echo "$data in $out" > $out'' { inherit data; };
    many = drv "many" "echo 1 > $out; echo 2 > $dev" { outputs = [ "out" "dev" ]; };
    text = builtins.readFile refers;
  in {
    values = {
      imported = import made { n = 5; };
      text = builtins.readFile data;
      dev = builtins.readFile many.dev;
      exists = map builtins.pathExists [ "${data}" "${data}/none" ];
      type = builtins.readFileType data;
      hash = builtins.hashFile "sha256" data;
      copy = builtins.path { path = data; name = "copy"; };
      context = builtins.attrNames (builtins.getContext text);
      plain = builtins.getContext (builtins.readFile data);
      json = builtins.fromJSON (builtins.readFile (drv "json" "echo '{\"a\": [1]}' > $out" { }));
    };
    # What was read is needed to build it, and what that refers to.
    user = drv "user" ''read -r l < $data; echo "$l, $text" > $out'' {
      inherit text; data = builtins.path { path = data; name = "copy"; };
    };
    broken = import (drv "broken" "echo oh no; exit 3" { });
  }; }"#;

#[test]
fn imports_are_built() {
    if !works("nix") || (std::env::var_os("RHIZO_BWRAP").is_none() && !works("bwrap")) {
        return;
    }
    let dir = std::env::temp_dir().join(format!("rhizo-import-{}", std::process::id()));
    fs::create_dir_all(dir.join("flake/files")).unwrap();
    let dir = TempDir(dir.canonicalize().unwrap());
    let system = Command::new("nix").args(["config", "show", "system"]).output().unwrap().stdout;
    let system = String::from_utf8(system).unwrap().trim().to_owned();
    // Something unique, so that no store has it. Process IDs come round again.
    let id = format!("rhizo-import-{}", std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos());
    let flake = FLAKE.replace("ID", &id).replace("SYSTEM", &system);
    fs::write(dir.0.join("flake/flake.nix"), flake).unwrap();
    fs::write(dir.0.join("flake/files/one.nix"), format!("{{ n }}: [ n \"{id}\" ]\n")).unwrap();
    let flake = format!("path:{}", dir.0.join("flake").display());

    let rhizo = |args: &[&str]| -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_rhizo"));
        command.args(args).env("XDG_CACHE_HOME", dir.0.join("cache")).output().unwrap()
    };
    let parsed = |out: Output| -> Json {
        let text = String::from_utf8(out.stdout).unwrap();
        assert!(out.status.success(), "{text}{}", String::from_utf8_lossy(&out.stderr));
        json::parse(text.lines().last().unwrap()).unwrap()
    };
    let values = |json: Json| json.get("value").unwrap().clone();

    let first = rhizo(&["eval", "--json", &format!("{flake}#values")]);
    let note = String::from_utf8_lossy(&first.stderr).into_owned();
    let said = String::from_utf8_lossy(&first.stdout);
    assert_eq!(note.matches("rhizo: building ").count(), 5, "{note}{said}");
    let ours = values(parsed(first));
    // Now it is all there.
    let again = rhizo(&["eval", "--json", &format!("{flake}#values")]);
    assert!(again.stderr.is_empty(), "{}", String::from_utf8_lossy(&again.stderr));
    assert_eq!(values(parsed(again)), ours);

    let broken = rhizo(&["eval", "--json", &format!("{flake}#broken")]);
    let text = String::from_utf8(broken.stdout).unwrap();
    assert!(!broken.status.success() && text.contains("build.failed"), "{text}");

    // The same with a store root, and a build that needs what was read.
    let root = dir.0.join("root");
    let to = format!("--store-root={}", root.display());
    let cache = "--cache=file:///nonexistent-rhizo-test-cache";
    let user = format!("{flake}#user");
    let dry = parsed(rhizo(&["build", "--json", "--dry-run", cache, &to, &user]));
    assert!(dry.get("plan").is_some() && !root.exists());
    let built = parsed(rhizo(&["build", "--json", cache, &to, &user]));
    let path = built.get("result").and_then(|r| r.get("path")?.as_str()).unwrap();
    let built = fs::read_to_string(root.join(&path[1..])).unwrap();

    let nix = |args: &[&str]| {
        let features = ["--extra-experimental-features", "nix-command flakes"];
        let out = Command::new("nix").args(args).args(features).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap()
    };
    let theirs = nix(&["eval", "--json", &format!("{flake}#values")]);
    assert_eq!(ours, json::parse(theirs.trim()).unwrap(), "\n{}\n{theirs}", ours.dump());
    let theirs = nix(&["build", "--no-link", "--print-out-paths", &user]);
    assert_eq!((path, built), (theirs.trim(), fs::read_to_string(theirs.trim()).unwrap()));

    // Nix has built it, so nothing has to be built by anyone else.
    fs::write(dir.0.join("flake/files/two"), "").unwrap();
    rhizo_core::nar::remove_tree(&dir.0.join("cache")).unwrap();
    let from_host = rhizo(&["eval", "--json", &format!("{flake}#values.context")]);
    assert!(from_host.stderr.is_empty(), "{}", String::from_utf8_lossy(&from_host.stderr));
    assert_eq!(Some(&values(parsed(from_host))), ours.get("context"));
}
