# Working on rhizo

- Read OBJECTIVES.md first. It holds the goals (G*), decisions (S*, D*) and
  milestones (M*). Update its §8 progress when you finish part of a milestone.
- Commands: `nix develop -c cargo test`, `nix develop -c cargo clippy --all-targets`,
  `nix develop -c cargo fmt`, `nix build`.
- Every commit must build and pass tests and clippy on its own (OBJECTIVES.md §6).
  Keep commits small. The commit-msg hook adds the `Change-Id:` trailer; never
  edit or remove one.
- Compatibility with Nix is checked, not assumed. Any code that must match Nix
  gets a differential test in `crates/rhizo-core/tests/parity.rs` against the
  real `nix`. The test must skip when `nix` is absent.
- Minimalism (G9): ask before adding a dependency. Prefer a few dozen lines of
  our own code over a crate.
- CLI: every command takes `--json` (newline-delimited JSON). Exit codes are 0
  for success, 1 when a check fails, 2 for a usage or input error. Errors carry
  a stable `code()`.
- In a fresh clone, run `git config core.hooksPath .githooks` before the first
  commit, or commits get no `Change-Id:`.
- Check a series of commits one by one before handing it over:
  `git rebase <base> --exec 'nix develop -c bash -c "cargo test -q && cargo clippy -q --all-targets -- -D warnings && cargo fmt --check" && nix build'`.
- Tests that need `nix`, `bwrap` (build sandbox) or the network skip when
  those are missing (`RHIZO_NETWORK=0` and `RHIZO_PARITY_NIXPKGS=0` skip
  on purpose). A green run without them proves much less, so say which ones
  ran. `cargo test -- --ignored` adds the slow `hello` rebuild against
  cache.nixos.org.
- Where work stands and what is next: OBJECTIVES.md §8, the "Open" lists.
