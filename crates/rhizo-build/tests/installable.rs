//! Installables that rhizo evaluates, compared with what Nix makes of them.
//! Skips (and says so) without `nix`; `RHIZO_PARITY_NIXPKGS=0` skips it too.

use rhizo_build::{host, installable};

#[test]
fn nixpkgs_installables_as_in_nix() {
    if std::env::var("RHIZO_PARITY_NIXPKGS").as_deref() == Ok("0") {
        return eprintln!("skipping: RHIZO_PARITY_NIXPKGS=0");
    }
    if let Err(e) = host::flake_source("nixpkgs") {
        return eprintln!("skipping: cannot resolve nixpkgs: {e}");
    }
    let installables = [
        "nixpkgs#hello",
        // `bin` and `man`, but only `dev` of the same derivation.
        "nixpkgs#openssl",
        "nixpkgs#openssl.dev",
        "nixpkgs#openssl^*",
        "nixpkgs#openssl^out,dev",
        "nixpkgs#openssl.dev^out",
        "nixpkgs#python3Packages.numpy",
        "nixpkgs#legacyPackages.x86_64-linux.glibc",
    ];
    let ours = installable::instantiate(&installables, None).unwrap();
    assert!(!ours.evaluated.drvs.is_empty(), "left to nix");
    for (i, target) in installables.iter().zip(&ours.targets) {
        assert_eq!(*target, host::resolve(i).unwrap(), "{i}");
        // The same file as Nix wrote.
        let drv = target.drv_path.to_string();
        let text = ours.derivation(&drv).unwrap().to_aterm();
        assert_eq!(text, std::fs::read_to_string(&drv).unwrap(), "{i}");
    }

    let code = |i: &str| installable::instantiate(&[i], None).err().unwrap().code();
    assert_eq!(code("nixpkgs#no-such-package"), "eval.no-attribute");
    assert_eq!(code("nixpkgs#lib"), "eval.error");
    assert_eq!(code("nixpkgs#a..b"), "build.usage");
}
