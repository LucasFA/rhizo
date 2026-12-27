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
