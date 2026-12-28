//! `rhizo check` on packages from the real nixpkgs. `RHIZO_PARITY_NIXPKGS=0`
//! skips this.

use std::process::Command;

fn check(args: &[&str]) -> (Option<i32>, String) {
    let out =
        Command::new(env!("CARGO_BIN_EXE_rhizo")).args(["check", "--json"]).args(args).output().unwrap();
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
}
