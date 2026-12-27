# rhizo

A typed, agent-first package manager that uses nixpkgs and flakes, and aims to
replace Nix eventually. It is a research prototype for now. See
[OBJECTIVES.md](OBJECTIVES.md) for goals, decisions and progress.

## Status

`rhizo-core` implements the data model rhizo shares with Nix: Nix base 32,
store paths, NAR serialization, and `.drv` parsing, printing and hashing. It
matches Nix exactly on every derivation in the closures of `hello`, `python3`,
`git`, `ripgrep`, `ghc`, `firefox` and `texliveMedium`.

```console
$ rhizo drv check --closure $(nix eval --raw nixpkgs#firefox.drvPath)
3474 ok, 0 mismatched, 0 errors (3474 derivations)
$ rhizo nar hash --json ./some/dir
{"path":"./some/dir","narHash":"sha256:…","narSize":…}
```

## Development

```sh
git config core.hooksPath .githooks   # adds Change-Id trailers (OBJECTIVES.md §6)
nix develop -c cargo test             # unit tests and parity tests against real nix
nix build                             # the package; parity tests skip in the sandbox
```

`RHIZO_PARITY_NIXPKGS=0` skips the parity tests that evaluate nixpkgs.
