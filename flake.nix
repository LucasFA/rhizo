{
  description = "rhizo: a typed, agent-first, nixpkgs-compatible package manager";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      forAll = f: nixpkgs.lib.genAttrs systems (s: f nixpkgs.legacyPackages.${s});
    in
    {
      packages = forAll (pkgs: {
        default = pkgs.rustPlatform.buildRustPackage {
          pname = "rhizo";
          version = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).workspace.package.version;
          src = pkgs.lib.fileset.toSource {
            root = ./.;
            fileset = pkgs.lib.fileset.unions [
              ./Cargo.toml
              ./Cargo.lock
              ./crates
            ];
          };
          cargoLock.lockFile = ./Cargo.lock;
          # The binary lists the crates it is made of, for `cargo audit bin`.
          auditable = true;
          postFixup = "$READELF -SW $out/bin/rhizo | grep -q '[.]dep-v0'";
          # The build sandbox runs builders through bubblewrap.
          env.RHIZO_BWRAP = "${pkgs.bubblewrap}/bin/bwrap";
          # The parity tests need a real `nix`, which the sandbox lacks: they
          # skip themselves. Run them with `cargo test` in the dev shell.
          meta.mainProgram = "rhizo";
        };
      });

      checks = forAll (pkgs: {
        default = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
      });

      devShells = forAll (pkgs: {
        default = pkgs.mkShell {
          inputsFrom = [ self.packages.${pkgs.stdenv.hostPlatform.system}.default ];
          packages = with pkgs; [
            bubblewrap
            clippy
            rustfmt
            rust-analyzer
          ];
        };
        # For scripts/audit.
        audit = pkgs.mkShell {
          packages = with pkgs; [
            cargo
            cargo-cyclonedx
            cargo-deny
            zizmor
          ];
        };
      });

      formatter = forAll (pkgs: pkgs.nixfmt);
    };
}
