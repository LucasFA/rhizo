//! `rhizo check` on packages from the real nixpkgs. `RHIZO_PARITY_NIXPKGS=0`
//! skips this.

use std::process::Command;

fn check(args: &[&str]) -> (Option<i32>, String) {
    answer(Command::new(env!("CARGO_BIN_EXE_rhizo")).args(["check", "--json"]).args(args))
}

fn answer(command: &mut Command) -> (Option<i32>, String) {
    let out = command.output().unwrap();
    (out.status.code(), String::from_utf8(out.stdout).unwrap() + &String::from_utf8_lossy(&out.stderr))
}

#[test]
fn real_packages() {
    if !Command::new("nix").arg("--version").output().is_ok_and(|o| o.status.success()) {
        return eprintln!("skipping: nix not found");
    }
    if std::env::var("RHIZO_PARITY_NIXPKGS").as_deref() == Ok("0") {
        return eprintln!("skipping: RHIZO_PARITY_NIXPKGS=0");
    }
    let path = Command::new("nix").args(["eval", "--raw", "nixpkgs#path"]).output().unwrap();
    assert!(path.status.success(), "{}", String::from_utf8_lossy(&path.stderr));
    let path = String::from_utf8(path.stdout).unwrap();
    let files =
        ["he/hello", "ri/ripgrep", "jq/jq"].map(|p| format!("{}/pkgs/by-name/{p}/package.nix", path.trim()));
    let (code, out) = check(&["--as=Package", &files[0], &files[1], &files[2]]);
    assert_eq!(code, Some(0), "{out}");

    // It does look at them.
    let hello = std::fs::read_to_string(&files[0]).unwrap();
    let broken = hello.replacen("finalAttrs.version", "finalAttrs.verison", 1);
    assert_ne!(hello, broken);
    let file = std::env::temp_dir().join(format!("rhizo-check-{}.nix", std::process::id()));
    std::fs::write(&file, broken).unwrap();
    let (code, out) = check(&["--as=Package", file.to_str().unwrap()]);
    std::fs::remove_file(&file).unwrap();
    assert!(code == Some(1) && out.contains("did you mean 'version'?"), "{out}");

    // What sets and reads an option.
    let modules = format!("{}/nixos/modules", path.trim());
    let mut rdeps = Command::new(env!("CARGO_BIN_EXE_rhizo"));
    let (code, out) = answer(rdeps.args(["module", "rdeps", "services.redis", &modules]));
    for part in ["databases/redis.nix", "declares services.redis\n", "sets services.redis.servers\n"] {
        assert!(code == Some(0) && out.contains(part), "{part}: {out}");
    }

    // The options of NixOS, and files that nixpkgs lists as modules.
    let module = |name: &str| format!("{}/nixos/modules/{name}.nix", path.trim());
    let (code, out) = check(&[&module("services/networking/ssh/sshd"), &module("programs/git")]);
    assert_eq!(code, Some(0), "{out}");
    std::fs::write(
        &file,
        "{ config, lib, ... }: {
          services.openssh.enable = lib.mkDefault true;
          networking.firewall.allowedTCPPorts = lib.mkIf config.services.openssh.enable [ \"22\" ];
          users.users.me = { isNormalUser = true; extraGroups = \"wheel\"; };
          networking.hostNme = \"a\";
          services.mine.enable = true;
        }",
    )
    .unwrap();
    let (code, out) = check(&["--as=NixosModule", file.to_str().unwrap()]);
    std::fs::remove_file(&file).unwrap();
    for part in ["expected Int, found", "expected [String], found", "misspelt 'hostName'", r#""errors":3"#] {
        assert!(code == Some(1) && out.contains(part), "{part}: {out}");
    }
}

/// Files of two flakes, each checked against the nixpkgs that it is locked to.
#[test]
fn locked_nixpkgs() {
    let dir = std::env::temp_dir().join(format!("rhizo-check-locked-{}", std::process::id()));
    let write = |name: &str, text: &str| {
        let file = dir.join(name);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, text).unwrap();
        file.display().to_string()
    };
    let system = format!("{}-linux", std::env::consts::ARCH);
    let mut files = Vec::new();
    for (flake, has) in [("a", "old"), ("b", "new")] {
        let set = format!("{{ lib = {{ }}; stdenv = {{ }}; {has} = {{ }}; }}");
        let nixpkgs = format!("{{ outputs = _: {{ legacyPackages.{system} = {set}; }}; }}");
        write(&format!("nixpkgs-{flake}/flake.nix"), &nixpkgs);
        let path = dir.join(format!("nixpkgs-{flake}")).display().to_string();
        write(&format!("{flake}/flake.nix"), "{ outputs = _: { }; }");
        write(
            &format!("{flake}/flake.lock"),
            &format!(
                r#"{{"version":7,"root":"root","nodes":{{"root":{{"inputs":{{"nixpkgs":"n"}}}},
                  "n":{{"locked":{{"type":"path","path":"{path}"}},"original":{{"type":"indirect","id":"nixpkgs"}}}}}}}}"#
            ),
        );
        files.push(write(&format!("{flake}/pkgs/package.nix"), "{ old }: old"));
    }
    // Packages of other sets than nixpkgs itself.
    files.push(write("b/tcl/by-name/fo/foo/package.nix", "{ old }: old"));
    files.push(write("b/python-modules/foo/default.nix", "{ old }: old"));
    let mut command = Command::new(env!("CARGO_BIN_EXE_rhizo"));
    command.args(["check", "--json"]).args(&files).env("XDG_CACHE_HOME", dir.join("cache"));
    let (code, out) = answer(&mut command);
    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!(code, Some(1), "{out}");
    assert_eq!(out.matches("nixpkgs has no 'old'").count(), 1, "{out}");
    assert!(out.contains("b/pkgs/package.nix"), "{out}");
}
