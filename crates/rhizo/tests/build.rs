//! `rhizo build` of flakes that rhizo evaluates itself: the host's store has
//! none of it, and what comes out is what Nix builds. Skips (and says so)
//! without `nix` or `bwrap`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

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

#[test]
fn sources_and_derivations_come_from_the_evaluation() {
    if !works("nix") || (std::env::var_os("RHIZO_BWRAP").is_none() && !works("bwrap")) {
        return;
    }
    let dir = std::env::temp_dir().join(format!("rhizo-build-flake-{}", std::process::id()));
    fs::create_dir_all(dir.join("flake/src/sub")).unwrap();
    let dir = TempDir(dir.canonicalize().unwrap());
    let system = Command::new("nix").args(["config", "show", "system"]).output().unwrap().stdout;
    let system = String::from_utf8(system).unwrap().trim().to_owned();
    // Something unique, so that no store has it. Process IDs come round again.
    let id = std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos();
    let flake = r#"{ outputs = { self }: let
        drv = name: script: extra: derivation ({
          name = "ID-${name}"; system = "SYSTEM"; builder = "/bin/sh"; args = [ "-c" script ];
        } // extra);
        text = builtins.toFile "text" "see ${builtins.toFile "other" "ID"}";
        cat = "while read -r l; do echo $l; done";
      in { packages.SYSTEM.default = drv "all" ''
          { ${cat} < $dep; ${cat} < $whole/flake.nix; ${cat} < $text; ${cat} < $flat
            for f in $some/* $some/sub/*; do echo "''${f#$some}"; done; ${cat} < $one; $run; } > $out
        '' {
          dep = drv "dep" "echo dep ID > $out" { };
          whole = self; inherit text; one = ./src/one; run = ./src/run;
          some = builtins.filterSource (path: type: baseNameOf path != "two") ./src;
          flat = builtins.path { path = ./src/run; name = "flat"; recursive = false; };
          drv = (drv "other" "echo > $out" { }).drvPath;
        }; }; }"#;
    let write = |name: &str, text: &str| fs::write(dir.0.join("flake").join(name), text).unwrap();
    write("flake.nix", &flake.replace("ID", &format!("rhizo-{id}")).replace("SYSTEM", &system));
    write("src/one", &format!("one {id}\n"));
    write("src/two", "two");
    write("src/run", &format!("#!/bin/sh\necho it runs {id}\n"));
    write("src/sub/three", "three");
    let run = dir.0.join("flake/src/run");
    fs::set_permissions(run, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();

    let installable = format!("path:{}", dir.0.join("flake").display());
    let build = |extra: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_rhizo"))
            .args(["build", "--json", "--cache=file:///nonexistent-rhizo-test-cache"])
            .arg(format!("--store-root={}", dir.0.join("root").display()))
            .args(extra)
            .arg(&installable)
            .env("XDG_CACHE_HOME", dir.0.join("cache"))
            .output()
            .unwrap();
        let text = String::from_utf8(out.stdout).unwrap();
        assert!(out.status.success(), "{text}{}", String::from_utf8_lossy(&out.stderr));
        text.lines().map(|line| json::parse(line).unwrap()).collect::<Vec<_>>()
    };
    let plan = &build(&["--dry-run"])[0];
    let list = |key: &str| plan.get("plan").and_then(|p| p.get(key)?.as_array()).unwrap();
    let paths: Vec<&str> = ["add", "build"].iter().flat_map(|k| list(k)).filter_map(Json::as_str).collect();
    // The flake, two texts, three of its files and `src`, and a derivation as a file.
    assert_eq!((list("add").len(), list("build").len()), (8, 3), "{}", plan.dump());
    assert!(paths.iter().all(|p| !Path::new(p).exists()), "{paths:?}");

    let result = build(&[]);
    let result = result.last().unwrap().get("result").unwrap();
    let get = |key: &str| result.get(key).and_then(Json::as_str).unwrap();
    let ours = fs::read_to_string(dir.0.join("root").join(&get("path")[1..])).unwrap();
    let out = Command::new("nix")
        .args([
            "--extra-experimental-features",
            "nix-command flakes",
            "build",
            "--no-link",
            "--print-out-paths",
        ])
        .arg(&installable)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let path = String::from_utf8(out.stdout).unwrap();
    assert_eq!(path.trim(), get("path"));
    assert_eq!(fs::read_to_string(path.trim()).unwrap(), ours);
    assert!(ours.contains("it runs") && ours.contains("/sub/three") && !ours.contains("two\n"), "{ours}");
}
