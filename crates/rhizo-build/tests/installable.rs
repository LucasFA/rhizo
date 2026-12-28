//! Installables that rhizo evaluates, compared with what Nix makes of them.
//! Skips (and says so) without `nix`; `RHIZO_PARITY_NIXPKGS=0` skips it too.

use std::fs;

use rhizo_build::{host, installable};
use rhizo_eval::Update;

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

/// A whole system: the module system is the hardest that evaluators get.
#[test]
fn nixos_as_in_nix() {
    const FLAKE: &str = r#"{ outputs = { self, nixpkgs }: {
      nixosConfigurations.desktop = nixpkgs.lib.nixosSystem {
        system = "x86_64-linux";
        modules = [ ./disk.nix ({ pkgs, ... }: {
          system.stateVersion = "26.11";
          services.desktopManager.plasma6.enable = true;
          services.postgresql.enable = true;
          services.nginx = { enable = true; virtualHosts."a.example".locations."/".return = "404"; };
          virtualisation.docker.enable = true;
          users.users.me = { isNormalUser = true; extraGroups = [ "wheel" ]; packages = [ pkgs.git ]; };
          networking.firewall.allowedTCPPorts = [ 80 ];
        }) ];
      };
      system = self.nixosConfigurations.desktop.config.system.build.toplevel;
    }; }"#;
    if std::env::var("RHIZO_PARITY_NIXPKGS").as_deref() == Ok("0") {
        return eprintln!("skipping: RHIZO_PARITY_NIXPKGS=0");
    }
    if let Err(e) = host::flake_source("nixpkgs") {
        return eprintln!("skipping: cannot resolve nixpkgs: {e}");
    }
    let dir = std::env::temp_dir().join(format!("rhizo-nixos-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("flake.nix"), FLAKE).unwrap();
    let disk = r#"{ fileSystems."/" = { device = "/dev/sda1"; fsType = "ext4"; }; boot.loader.grub.device = "/dev/sda"; }"#;
    fs::write(dir.join("disk.nix"), disk).unwrap();
    let flake = format!("path:{}", dir.canonicalize().unwrap().display());
    installable::write_lock(&flake, &Update::default(), false).unwrap();
    let system = format!("{flake}#system");
    let (ours, theirs) = std::thread::scope(|s| {
        let theirs = s.spawn(|| host::resolve(&system).unwrap());
        (installable::instantiate(&[&system], None).unwrap(), theirs.join().unwrap())
    });
    assert_eq!(ours.targets, [theirs]);
    assert!(!ours.evaluated.drvs.is_empty(), "left to nix");
    fs::remove_dir_all(&dir).unwrap();
}
