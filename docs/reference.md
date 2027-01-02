# rhizo reference

What each part of rhizo does, in detail. New here? Start with the
[README](../README.md). `rhizo help` lists every command and its options, and
[OBJECTIVES.md](../OBJECTIVES.md) has the goals, decisions and progress.

## Running and installing

`rhizo run` and `rhizo shell` do what `nix run` and `nix shell` do, also on
machines that don't have Nix. What they need is downloaded or built into rhizo's
cache, and only the program itself sees it in `/nix/store`:

```console
$ rhizo run nixpkgs#hello -- --greeting=hey
hey
$ rhizo shell nixpkgs#jq nixpkgs#ripgrep
```

`rhizo develop` gives the environment of the flake's `devShells`, or of a
package's build, as `nix develop` does: the same variables and functions.
`rhizo develop -- make` runs one command in it.

`rhizo install` keeps packages, for the current user and without root. Their
programs are in `~/.local/share/rhizo/current/bin`, which belongs in the `PATH`.
Every change makes a new generation, and `rhizo undo` goes back to the one
before. `rhizo upgrade` installs what the flakes have now, and `rhizo clean`
removes what no generation of the last 30 days needs.

Both `install` and `upgrade` say first which packages change. With `--dry-run`,
that is all they do:

```console
$ rhizo upgrade --dry-run
plan: substitute 15 paths (15.6 MiB), copy 0 sources, import 0 from the host store, build 0 derivations
  apply exactly this with --plan=002ildi26l944467h0pjhsiwjfxfd51r
  changed  ripgrep  15.1.0 → 16.0.0
  rebuilt  jq  1.8.2
  changed  fd  10.4.2 → 10.5.2
```

`rebuilt` means that the version is the same, but something it is built from has
changed.

```console
$ rhizo install nixpkgs#ripgrep nixpkgs#jq
generation 1 (current): install nixpkgs#ripgrep nixpkgs#jq
  ripgrep  nixpkgs#ripgrep: rg
  jq  nixpkgs#jq: jq
$ rhizo remove jq
generation 2 (current): remove jq
  ripgrep  nixpkgs#ripgrep: rg
$ rhizo undo
generation 1 (current): install nixpkgs#ripgrep nixpkgs#jq
  ripgrep  nixpkgs#ripgrep: rg
  jq  nixpkgs#jq: jq
```

## Checking Nix files

`rhizo check` finds mistakes in Nix files without evaluating them, also in
branches that are never taken. Types are comments, so the files stay plain Nix:

```console
$ cat tool.nix
#: type System = "x86_64-linux" | "aarch64-linux"
#: { pkgs : Nixpkgs, system : System } -> Drv
{ pkgs, system }:
let
  #: { name : String, script : String, deps? : [Drv] } -> Drv
  mkTool = { name, script, deps ? [ ] }:
    pkgs.runCommand name { nativeBuildInputs = deps; } script;
in
mkTool {
  name = "greeting-${system}";
  script = "${pkgs.helo}/bin/hello > $out";
  dpes = [ pkgs.ripgrep ];
}

$ rhizo check tool.nix
tool.nix:11:20: Nixpkgs has no attribute 'helo'; did you mean 'halo'? [type.no-attribute]
    script = "${pkgs.helo}/bin/hello > $out";
                     ^^^^
tool.nix:12:3: attribute 'dpes' is not expected; did you mean 'deps'? [type.unexpected]
    dpes = [ pkgs.ripgrep ];
    ^^^^
1 files, 2 errors, 0 hints
```

What it finds is an error or a hint:

- An **error** is surely wrong. Nix fails if it gets there, even if it never does
  with your settings. In a file with types, what these don't allow is an error too.
- A **hint** may be right. Hints are for names that look misspelt where any name is
  allowed, for files that aren't there (yet), for arguments of a `package.nix` that
  its caller may give, and for values that are unusual but work, such as
  `dontStrip = 1`.

Only errors make the exit code 1. With `--json`, each line has a `severity`, and in
an editor hints are warnings.

A `#:` comment stands above the binding, argument or expression it describes:

| Type | Meaning |
|------|---------|
| `String`, `Path`, `Int`, `Float`, `Bool`, `Null`, `Any` | |
| `"a" \| "b"` | one of these |
| `[T]`, `T -> U` | a list, a function |
| `{ a : T, b? : U }` | a set with `a`, perhaps `b`, and nothing else |
| `{ a : T, ... }`, `{ ... : T }` | with other attributes, and those of type `T` |
| `A & { b : U }` | the set type `A` with `b` added or replaced |
| `a -> [a]` | small letters: any type, but the same one each time |
| `Fix T` | a `T`, or a function `finalAttrs: T` |
| `Drv`, `Nixpkgs`, `Lib`, `Stdenv`, `PythonPackages` | a derivation, and the sets of nixpkgs |

`#: type System = "x86_64-linux" | "aarch64-linux"` names a type, and
`#: import System from ./types.nix` takes it from another file. Values that are
imported with `import` or `callPackage` keep their types.

The comments in nixpkgs use a similar notation, which has no official definition:
see [type notation](type-notation.md).

Files without types are checked too, for names and for what is wrong whatever
the values are. A `package.nix` is checked as `callPackage` would call it, and a
`flake.nix` as a flake; `--as=Package` does so for other files. Files for the
`callPackage` of `python3Packages` are a `PythonPackage` (likewise
`HaskellPackage`, `OcamlPackage`, …), and those of a set of your own, which has
names that nixpkgs doesn't, a `ScopePackage`. In nixpkgs itself, the directory
says which set a `package.nix` is for. What a `default.nix` or `flake.nix` next
to it or above it gives to a `package.nix`, as in `callPackage ./package.nix {
version = "1"; }`, is known too. `--fix` corrects misspelt names in
the files, where it is clear what was meant.

Modules of NixOS are checked against the options of the nixpkgs they are for:

```console
$ ls
configuration.nix  hardware-configuration.nix
$ rhizo check configuration.nix
configuration.nix:3:3: hint: 'hostNme' looks like a misspelt 'hostName' [type.misspelt]
    networking.hostNme = "nixos";
    ^^^^^^^^^^^^^^^^^^
configuration.nix:4:43: expected Int, found "80" [type.mismatch]
    networking.firewall.allowedTCPPorts = [ "80" 443 ];
                                            ^^^^
1 files, 1 errors, 1 hints
```

This is so for `hardware-configuration.nix`, the `configuration.nix` next to it,
the modules in a `nixosSystem` of a `flake.nix`, the machines of NixOS tests, and
files that start with `#: NixosModule`. Options that nixpkgs doesn't have are
allowed, since other modules may add them, unless they look misspelt.

A `configuration.nix` with no `hardware-configuration.nix` next to it isn't
taken for a module of NixOS, so most mistakes in it go unnoticed. Packages that
don't exist, as in `[ pkgs.helo ]`, aren't reported in modules at all, since an
overlay may add them.

### In an editor

`rhizo lsp` is a language server: an editor that starts it for Nix files shows
these errors and their fixes, types, and the names that could be somewhere. In
Neovim:

```lua
vim.lsp.config("rhizo", { cmd = { "rhizo", "lsp" }, filetypes = { "nix" }, root_markers = { "flake.nix" } })
vim.lsp.enable("rhizo")
```

## Modules of NixOS

`rhizo module rdeps` lists what sets or reads an option of NixOS, or one below
it: what would be affected if a module changed or went away. It looks in the
nixpkgs that you are in, or else in the locked one, or only in the files and
directories that you name, such as your own configuration:

```console
$ rhizo module rdeps services.dysnomia
nixos/modules/services/misc/dysnomia.nix:96:5: declares services.dysnomia
nixos/modules/services/misc/disnix.nix:48:5: sets services.dysnomia.enable
nixos/modules/services/misc/disnix.nix:93:11: reads services.dysnomia.package
1 of 4289 files use services.dysnomia
```

It reads the files without evaluating them, in well under a second, and so also
finds what only some configurations do. It doesn't find names that are computed,
nor what a file does through a function of another file.

`rhizo module list` lists the modules of NixOS: their options, whether they have
a maintainer, what uses and tests them, and the errors that `check` finds in
them. Filters pick some, and with several a module has to fit all of them:

| Filter | Only modules |
|--------|--------------|
| `--unmaintained` | without a maintainer |
| `--untested` | whose options no test of NixOS sets or reads |
| `--unused` | whose options no other module sets or reads, or only modules that fit these filters as well |
| `--errors` | with errors. This comes last, so it doesn't change what counts as unused |

`--hints` isn't a filter: it also shows the hints of `check`, which may be right.
Together with `--errors`, it lists the modules that have either.

What uses or tests a module without options can't be told, so `--untested` and
`--unused` leave those out. All of the first three together give the modules
that nobody seems to look after:

```console
$ rhizo module list --unmaintained --untested --unused
…
nixos/modules/services/misc/disnix.nix: services.disnix (no maintainer)
…
nixos/modules/services/misc/dysnomia.nix: services.dysnomia (no maintainer)
  used by nixos/modules/services/misc/disnix.nix
  293:15: expected [String], found "final.target" [type.mismatch]
…
473 of the 2155 modules in NixOS are listed, and 11 of those have errors
```

`disnix` uses `dysnomia`, but nothing uses `disnix`, so both count as unused.
These are worth a look, no more: people may use a module that nothing in nixpkgs
does. `check` also misses some errors, such as a package that nixpkgs removed but
still has a message for. This is a list, not a check, so errors
don't change the exit code.

## What a package needs

Closure queries need nothing installed; they read narinfos from the host
store or the cache:

```console
$ rhizo closure nixpkgs#git | head -4
87 paths, 386.1 MiB
     added        size  path
 386.1 MiB    59.8 MiB  b532kbnryf5cnyzrvbwvrzw0qp14vq5y-git-2.56.1
 153.5 MiB   137.5 MiB  phzh0ymkfypfmmcgcdmj6rhd73iypiax-python3-3.14.10

$ rhizo why nixpkgs#hello libunistring
f2i0dpmh1pbk1mbjn4kbp1ddixm946ma-libunistring-1.4.2
  chain: hello-2.12.3 → glibc-2.44-79 → libidn2-2.3.8 → libunistring-1.4.2
  referred to directly by 1: libidn2-2.3.8

$ rhizo diff nixpkgs#gitMinimal nixpkgs#git | head -3
31 paths, 153.7 MiB → 87 paths, 386.1 MiB (+232.5 MiB)
added    bzip2                             1.0.8                 +86.9 KiB
added    gdbm                              1.26-lib             +452.6 KiB
```

"Added" is what would leave the closure without that path: python3 is 153.5
MiB of git's closure.

`rhizo rebuilds` answers the same kind of question about building: what has to
be built again if something changes.

```console
$ rhizo rebuilds nixpkgs#git zlib | sed -n 5,7p
473 of 1252 derivations rebuild, at least 93 of them one after another
   1  python-3.14.6  (uses zlib-1.4)
   2  glibc-2.44  (uses python-3.14.6)
```

`rhizo sbom` lists what a package consists of: every program and library in its
closure, with the addresses and hashes of the sources and with the patches,
those for CVEs marked. It is a CycloneDX document, which vulnerability scanners
read, or one line for each package with `--json`. Libraries that a package
brings along in its own sources, such as Rust crates, are not listed.

```console
$ rhizo sbom nixpkgs#git > git.cdx.json
```

## Finding packages

`rhizo index` evaluates every package of a flake once (nixpkgs takes about 5
minutes) and keeps the output paths. After that, lookups and searches evaluate nothing, and neither do
`closure`, `why` and `diff`:

```console
$ rhizo index nixpkgs
https://releases.nixos.org/nixpkgs/nixpkgs-27.05pre1152040.dc6ea0273c33/nixexprs.tar.zst?narHash=…
x86_64-linux: 140715 packages, 29898 refused (unfree, broken, …), 0 failed to evaluate

$ rhizo lookup nixpkgs firefox vscode
firefox^out  /nix/store/1lgd5di6gs00nzi705rzy6vqsqgn16qw-firefox-162.0.2
vscode  refused by the flake (unfree, broken, insecure, …)

$ rhizo lookup nixpkgs /nix/store/x52lzqsw0akbghagjdk7w9q89ydjdy3j-hello-2.12.3
/nix/store/x52lzqsw0akbghagjdk7w9q89ydjdy3j-hello-2.12.3  hello^out
/nix/store/x52lzqsw0akbghagjdk7w9q89ydjdy3j-hello-2.12.3  tests.config.allowPkgsInPermittedInsecurePackages^out

$ rhizo search --most=2 json processor
cq 2026.01.09-17.19  runs cq
  Clojure Query: A Command-line Data Processor for JSON, YAML, EDN, XML and more
jq 1.8.2  runs jq
  Lightweight and flexible command-line JSON processor
2 of 6 packages; --most=N shows more
```

`rhizo provides` finds packages by the files in them: programs, libraries,
headers, and what pkg-config and CMake read. It needs `rhizo index --files`,
which takes a minute or two to get the lists of files that the cache has.

```console
$ rhizo provides nslookup zlib.h --most=2
dig^dnsutils  bin/nslookup
bind^dnsutils  bin/nslookup  (and 2 other names)
2 of 3 files; --most=N shows more
zlib^dev  include/zlib.h  (and 1 other names)
lzham^out  include/zlib.h
2 of 34 files; --most=N shows more
```

## Building and downloading

```console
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
(on `build` and `substitute`) prints the plan without doing anything. The plan
has an ID, and with `--plan=ID` rhizo does exactly that plan. If anything in it
has changed since, it does nothing and says so.

Until rhizo has its own daemon, it writes to a separate *store root*
(`DIR/nix/store/…`) rather than to `/nix/store` itself. Store paths, and
therefore hashes, are unchanged.

## Evaluating and locking flakes

`rhizo eval` evaluates a flake, a file or an expression with rhizo's own
evaluator. It fetches what `flake.lock` names, and builds and writes nothing:

```console
$ rhizo eval .
«derivation /nix/store/vi3chi11srjsb9g3jjpsbd4z6vvrc36i-rhizo-0.0.1.drv»

$ rhizo eval --json nixpkgs#hello.version
{"value":"2.12.3"}

$ rhizo eval --expr='{ a = 1 + 1; b = throw "lazy"; }'
{ a = 2; b = «error: lazy»; }
```

If `flake.nix` has changed since the inputs were locked, that is an error, and
`rhizo flake lock` fixes it. It writes the same file as `nix flake lock`:

```console
$ rhizo flake lock --update=nixpkgs
update  nixpkgs: … -> https://releases.nixos.org/nixpkgs/nixpkgs-27.05pre1152040.dc6ea0273c33/nixexprs.tar.zst?…
wrote /home/me/project/flake.lock
```

`rhizo flake inputs` reads a `flake.lock` (no evaluation, no fetching),
resolves `follows`, and flags sources locked at more than one version:

```console
$ rhizo flake inputs ~/src/nixvim
flake-parts              github:hercules-ci/flake-parts/ea2630b7470978622c7689a1ff75d2b389175399 (2026-11-01)
flake-parts/nixpkgs-lib  follows nixpkgs
nixpkgs                  github:NixOS/nixpkgs/7687e73ff4391c39d61e37f5628756e47bfb0cdf (2026-11-30)
systems                  github:nix-systems/default/d36eeed142f88b5a636f2e3856a53c61654cf29b (2026-10-05) [not a flake]
```

With `follows`, an input gets another version of its own inputs than its
authors have locked, and so probably tried. `rhizo flake follows` says which,
and how far apart they are:

```console
$ rhizo flake follows
treefmt/nixpkgs: 93 days newer, follows nixpkgs
  is   github:NixOS/nixpkgs/dc6ea0273c338051f4e9a3cbfc6f6525e1a04aa0 (2026-12-26)
  was  github:nixos/nixpkgs/8825bebf6324e0579d012936eff73379af284b6d (2026-09-23) in the lock file of treefmt
```

## Cleaning up

Sources, indexes and what evaluations need to have built are kept in
`~/.cache/rhizo`. `rhizo clean` removes what wasn't used for 30 days, or
`--older-than=DAYS`; `--dry-run` only says how much that is.

## For programs and agents

Every command takes `--json` and prints one object per line. `rhizo schema`
prints the JSON Schema of those lines, and errors carry a stable `code`.

`rhizo mcp` serves the same commands as tools for agents, over the Model
Context Protocol. For Claude Code: `claude mcp add rhizo -- rhizo mcp --read-only`.
Without `--read-only` it can also build into the `--store-root=DIR` that you
give it, install packages for you (or into another `--profile=DIR`), and update
lock files.

## How it is made

- **`rhizo-core`** implements the data model rhizo shares with Nix: Nix base
  32, store paths, NAR serialization and unpacking, narinfo, and `.drv`
  parsing, printing and hashing. It matches Nix exactly on every derivation in
  the closures of `hello`, `python3`, `git`, `ripgrep`, `ghc`, `firefox` and
  `texliveMedium`.
- **`rhizo-cache`** substitutes from binary caches (`https://` or `file://`)
  into a store root, checking signatures and NAR hashes.
- **`rhizo-build`** realises installables: it plans what to substitute,
  import or build, then builds in a bubblewrap sandbox that matches Nix's.
  It evaluates with `rhizo-eval`, and leaves what that can't do to `nix`.
- **`rhizo-nix`** parses Nix (the same syntax trees as `nix-instantiate
  --parse` for every file in nixpkgs) and checks types in it. The checker is
  young: most of nixpkgs has no types yet, and what has none isn't checked.
- **`rhizo-eval`** evaluates Nix, without `nix`. Every top-level package of
  nixpkgs gets the same derivation as from Nix. What an evaluation imports from
  a derivation, `rhizo-build` builds.

```console
$ rhizo drv check --closure $(nix eval --raw nixpkgs#firefox.drvPath)
3474 ok, 0 mismatched, 0 errors (3474 derivations)
```

`scripts/audit` checks rhizo's dependencies for known vulnerabilities, licences
and sources, checks the CI workflows, and writes an SBOM. CI also runs it every
week. The `rhizo` binary from `nix build` lists the crates it is made of, which
`cargo audit bin` and other scanners read.

`scripts/schedules` runs the tests of threads and processes under many thread
schedules in [Rewind VM](https://rewindvm.dev/). It needs KVM, and CI also runs
it.
