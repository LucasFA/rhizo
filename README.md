# rhizo

A typed, agent-first package manager that uses nixpkgs and flakes, and aims to
replace Nix eventually. It is a research prototype for now. See
[OBJECTIVES.md](OBJECTIVES.md) for goals, decisions and progress.

## Status

- **`rhizo-core`** implements the data model rhizo shares with Nix: Nix base
  32, store paths, NAR serialization and unpacking, narinfo, and `.drv`
  parsing, printing and hashing. It matches Nix exactly on every derivation in
  the closures of `hello`, `python3`, `git`, `ripgrep`, `ghc`, `firefox` and
  `texliveMedium`.
- **`rhizo-cache`** substitutes from binary caches (`https://` or `file://`)
  into a store root, checking signatures and NAR hashes.
- **`rhizo-build`** realises installables: it plans what to substitute,
  import or build, then builds in a bubblewrap sandbox that matches Nix's.
  Evaluation is still delegated to the host's `nix`.

```console
$ rhizo drv check --closure $(nix eval --raw nixpkgs#firefox.drvPath)
3474 ok, 0 mismatched, 0 errors (3474 derivations)

$ rhizo build --store-root=/tmp/r --rebuild nixpkgs#hello
plan: substitute 64 paths (97.5 MiB), import 0 from the host store, build 1 derivations
  build /nix/store/nm13s2fd5nw0jfw20kn4zbcbqkhfwqh8-hello-2.12.3.drv
  sandbox: bubblewrap 0.13.1, /bin/sh = /nix/store/zsr6…-busybox-1.37.0/bin/busybox
building /nix/store/nm13s2fd5nw0jfw20kn4zbcbqkhfwqh8-hello-2.12.3.drv
  | …
/nix/store/s8pga4pj15p7yhx2ksgcy12rif9xqbrc-hello-2.12.3  (bit-identical to cache.nixos.org)

$ unshare -rm sh -c 'mount --rbind /tmp/r/nix/store /nix/store &&
    exec /nix/store/s8pga4pj15p7yhx2ksgcy12rif9xqbrc-hello-2.12.3/bin/hello'
Hello, world!
```

`rhizo substitute` downloads store paths without building, and `--dry-run`
(on `build` and `substitute`) prints the plan without doing anything.

Until rhizo has its own daemon, it writes to a separate *store root*
(`DIR/nix/store/…`) rather than to `/nix/store` itself. Store paths, and
therefore hashes, are unchanged.

## Development

```sh
git config core.hooksPath .githooks   # adds Change-Id trailers (OBJECTIVES.md §6)
nix develop -c cargo test             # unit tests and parity tests against real nix
nix build                             # the package; parity tests skip in the sandbox
```

`RHIZO_PARITY_NIXPKGS=0` skips the parity tests that evaluate nixpkgs;
`RHIZO_NETWORK=0` skips the test that downloads from cache.nixos.org; and
`cargo test -- --ignored` adds the slow one that rebuilds `hello` and compares
it with cache.nixos.org. Build tests need `bwrap` (in the dev shell).
