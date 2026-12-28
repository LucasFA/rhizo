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
          # Its /bin/sh, on machines without Nix.
          env.RHIZO_SANDBOX_SHELL = "${pkgs.busybox-sandbox-shell}/bin/busybox";
          # The parity tests need a real `nix`, which the sandbox lacks: they
          # skip themselves. Run them with `cargo test` in the dev shell.
          meta.mainProgram = "rhizo";
        };

        # The tests of threads and processes, for scripts/schedules, which
        # builds this in a VM. In Nix's own sandbox bubblewrap may not work.
        schedules =
          let
            tests = self.packages.${pkgs.stdenv.hostPlatform.system}.default.overrideAttrs {
              pname = "rhizo-tests";
              buildPhase = "cargo test --offline --no-run --lib -p rhizo-core -p rhizo-build";
              installPhase = ''
                for crate in rhizo_core rhizo_build; do
                  install -D $(find target -path '*/deps/*' -name "$crate-*" -executable -type f) $out/bin/$crate
                done
              '';
              doCheck = false;
              postFixup = "";
            };
          in
          pkgs.runCommand "rhizo-schedules" { env.RHIZO_BWRAP = "${pkgs.bubblewrap}/bin/bwrap"; } ''
            set -o pipefail
            ${tests}/bin/rhizo_core tasks:: --nocapture 2>&1 | tee log
            ${tests}/bin/rhizo_build kill::tests::kills_a_sandbox --nocapture 2>&1 | tee -a log
            ! grep 'skipping: ' log
            touch $out
          '';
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
            zip # For tests.
          ];
          inherit (self.packages.${pkgs.stdenv.hostPlatform.system}.default) RHIZO_SANDBOX_SHELL;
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
