# rhizo

[![build](https://github.com/LucasFA/rhizo/actions/workflows/build.yml/badge.svg?branch=main)](https://github.com/LucasFA/rhizo/actions/workflows/build.yml)
[![checks](https://github.com/LucasFA/rhizo/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/LucasFA/rhizo/actions/workflows/ci.yml)
[![audit](https://github.com/LucasFA/rhizo/actions/workflows/audit.yml/badge.svg?branch=main)](https://github.com/LucasFA/rhizo/actions/workflows/audit.yml)

**rhizo is a package manager that works like Nix, and is built for AI agents as
well as people.** It uses the packages of nixpkgs and your flakes as they are,
and aims to replace Nix one day. For now it is a research prototype, for Linux
only.

- **See what will happen first.** Builds and installs can show a plan with an
  ID. Approve that ID, and rhizo does exactly that or nothing. One command
  undoes an install.
- **Find mistakes early.** `rhizo check` finds typos and wrong types in Nix
  files without running them. The files stay plain Nix.
- **Easy to use from programs.** Commands can answer in JSON, errors have stable
  codes, and agents can use rhizo as a set of tools (MCP).

It is written in Rust and evaluates Nix code itself. Every top-level package of
nixpkgs gets the same result as from Nix.

## Try it

With Nix, you need to have
[flakes turned on](https://wiki.nixos.org/wiki/Flakes#Setup): rhizo doesn't work
with a Nix that has them off. This runs a program with rhizo and installs nothing:

```console
$ nix run github:LucasFA/rhizo -- run nixpkgs#hello
rhizo: to download: 5 (8 MiB), to build: 0
Hello, world!
```

For the rest of this page, get a shell that has rhizo:

```sh
nix shell github:LucasFA/rhizo
```

Without Nix, see the [FAQ](FAQ.md#do-i-need-nix).

**Install something, and undo it.** This needs no root. The programs are in
`~/.local/share/rhizo/current/bin`, so add that to your `PATH`.

```console
$ rhizo install nixpkgs#ripgrep nixpkgs#jq
generation 1 (current): install nixpkgs#ripgrep nixpkgs#jq
  ripgrep 16.0.0  nixpkgs#ripgrep: rg
  jq 1.8.2  nixpkgs#jq: jq
$ rhizo remove jq
$ rhizo undo
```

With `--dry-run`, `rhizo install` only says what it would download and build, and
`rhizo upgrade` also which versions change, as in `ripgrep  15.1.0 → 16.0.0`.

**Check a file.** This `package.nix` has one sure mistake, and two likely ones:

```nix
{ lib, stdenv, cmake, zlibb }:
stdenv.mkDerivation {
  pname = "demo";
  version = "1.0";
  src = ./demo.tar.gz;
  nativeBuildInputs = cmake;
  buildInputs = [ zlibb ];
  cmakeFlag = [ "-DFOO=ON" ];
}
```

```console
$ rhizo check package.nix
package.nix:1:23: hint: nixpkgs has no 'zlibb'; did you mean 'zlib'? [type.no-package]
  { lib, stdenv, cmake, zlibb }:
                        ^^^^^
package.nix:6:23: expected [DrvInput], found the package cmake [type.mismatch]
    nativeBuildInputs = cmake;
                        ^^^^^
package.nix:8:3: hint: 'cmakeFlag' looks like a misspelt 'cmakeFlags' [type.misspelt]
    cmakeFlag = [ "-DFOO=ON" ];
    ^^^^^^^^^
1 files, 1 errors, 2 hints
```

An error is surely wrong: Nix fails if it gets there. A hint may be right: here,
whoever calls this file could pass a `zlibb`, and Nix ignores `cmakeFlag`. Only
errors make the check fail.

`rhizo check --fix` corrects typos where it is clear what was meant.

**Ask why a package needs another.** Nothing is installed for this:

```console
$ rhizo why nixpkgs#hello libunistring
iy4s6cy61z5bpwd7w00pf6vhxh3v50yd-libunistring-1.4.2
  chain: hello-2.12.3 → glibc-2.44-94 → libidn2-2.3.8 → libunistring-1.4.2
  referred to directly by 1: libidn2-2.3.8
```

## If you know Nix

| Nix | rhizo | |
|-----|-------|-|
| `nix run`, `nix shell`, `nix develop` | `rhizo run`, `rhizo shell`, `rhizo develop` | |
| `nix profile add`, `nix profile rollback` | `rhizo install`, `rhizo undo` | |
| `nix build` | `rhizo build --store-root=DIR` | Builds into `DIR`, not `/nix/store` |
| `nix build --dry-run` | `rhizo build --dry-run --store-root=DIR` | Both give the download size; rhizo's plan also has an ID to approve |
| `nix flake lock` | `rhizo flake lock` | Writes the same file |
| `nix eval` | `rhizo eval` | |
| `nix why-depends` | `rhizo why` | Works before anything is downloaded |
| | `rhizo check` | See below |

There is more, such as searching packages and listing what an update rebuilds:
see the [reference](docs/reference.md).

## Doesn't Nix already check this?

Only in part. NixOS options have types, but Nix checks a value only when it needs
it. What a module does when a service is on isn't checked while that service is
off, and a misspelt `cmakeFlag` in a package is no error at all.

`rhizo check` reads the code instead of running it, so it also sees the parts
that are switched off:

- **Names** are compared with those that exist in the nixpkgs your project uses.
  So `pkgs.helo` is an error, but only in packages and flakes: in a NixOS
  configuration, you may have added a package of that name yourself.
  Where unknown names are allowed, as for settings of packages, it only gives a
  hint for those that look like a slip of a known one.
- **Types** come from the options of NixOS, from a list that is part of rhizo, and
  from comments that you can add to your own files.

Where it doesn't know a type, it says nothing, and where Nix may accept something,
it only gives a hint. So an error is worth fixing, but rhizo doesn't find
everything, and it can't tell whether a package builds. The reference says
[what it checks](docs/reference.md#checking-nix-files).

## What it can't do yet

- Switch a NixOS system to a new configuration.
- Run on macOS.
- Write to `/nix/store` itself. rhizo keeps its own store in your home directory.
- Install manuals, shell completions and desktop files. Only programs are
  installed.

The [FAQ](FAQ.md) answers more questions, and [OBJECTIVES.md](OBJECTIVES.md) has
the goals, decisions and progress.

## Development

```sh
git config core.hooksPath .githooks   # adds Change-Id trailers (OBJECTIVES.md §6)
nix develop -c cargo test             # unit tests and parity tests against real nix
nix build                             # the package; parity tests skip in the sandbox
scripts/check-commits                 # every unpushed commit by itself, as CI does
```

`RHIZO_PARITY_NIXPKGS=0` skips the parity tests that evaluate nixpkgs;
`RHIZO_NETWORK=0` skips the test that downloads from cache.nixos.org; and
`cargo test -- --ignored` adds the slow one that rebuilds `hello` and compares
it with cache.nixos.org. Build tests need `bwrap` (in the dev shell).
