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

```console
$ rhizo drv check --closure $(nix eval --raw nixpkgs#firefox.drvPath)
3474 ok, 0 mismatched, 0 errors (3474 derivations)

$ rhizo substitute --store-root=/tmp/r --dry-run /nix/store/s8pga4pj15p7yhx2ksgcy12rif9xqbrc-hello-2.12.3
will fetch 5 paths (8.7 MiB to download, 36.7 MiB unpacked); 0 already present
  …
$ rhizo substitute --store-root=/tmp/r /nix/store/s8pga4pj15p7yhx2ksgcy12rif9xqbrc-hello-2.12.3
$ unshare -rm sh -c 'mount --rbind /tmp/r/nix/store /nix/store &&
    exec /nix/store/s8pga4pj15p7yhx2ksgcy12rif9xqbrc-hello-2.12.3/bin/hello'
Hello, world!
```

Until rhizo has its own daemon, it writes to a separate *store root*
(`DIR/nix/store/…`) rather than to `/nix/store` itself. Store paths, and
therefore hashes, are unchanged.

## Development

```sh
git config core.hooksPath .githooks   # adds Change-Id trailers (OBJECTIVES.md §6)
nix develop -c cargo test             # unit tests and parity tests against real nix
nix build                             # the package; parity tests skip in the sandbox
```

`RHIZO_PARITY_NIXPKGS=0` skips the parity tests that evaluate nixpkgs, and
`RHIZO_NETWORK=0` skips the test that downloads from cache.nixos.org.
