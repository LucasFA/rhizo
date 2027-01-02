# rhizo: objectives (draft v2)

> **[DECIDED]** items are settled. **[DECIDE]** items are still open.
> §8 tracks progress, and §10 lists prior art.

## 0. Decisions so far

| # | Decision | Status |
|---|----------|--------|
| S1 | **What it is:** a tool that eventually *replaces* Nix (evaluator, store, builder, CLI), not a layer on top of it | DECIDED |
| S2 | **Horizon:** a research prototype now, built so that it can become a daily driver | DECIDED |
| S3 | **Guiding principle:** minimalism. A small core, a small surface language, few dependencies. Packages and dev environments come first; NixOS system configuration comes later | DECIDED |
| S4 | **VCS:** Git, with change-based discipline (see §6) | DECIDED |
| S5 | **Implementation language:** Rust (see D1) | DECIDED |
| S6 | **Surface language:** a typed subset of Nix, with our own checker (see D2) | DECIDED |
| S7 | **Deterministic execution:** integrate Rewind VM (see D6) | LEANING YES |
| S8 | **Flakes are first-class:** rhizo reads, locks and evaluates flakes, and a project's entry point is a flake (see D7) | DECIDED |
| S9 | **Build sandbox:** bubblewrap (`bwrap`), not our own namespace code; its version is recorded in each output's provenance | DECIDED |
| S10 | **Cache client dependencies:** pure-Rust crates (`ureq`/`rustls` with `ring`, `ed25519-dalek`, `ruzstd`, `lzma-rust2`), kept in `rhizo-cache` | DECIDED |

## 1. Vision

A minimal, typed, Nix-style package manager, built for AI agents first:

1. **For agents first.** Every operation can be queried, planned, explained and
   undone through stable, machine-readable interfaces. Humans use the same
   interfaces through a thin CLI.
2. **Typed.** Errors show up as type errors before evaluation or building.
3. **Able to use nixpkgs and flakes.** It consumes nixpkgs and the flake
   ecosystem unmodified, with the same store paths and the same binary cache
   hits.
4. **Deterministic down to the machine.** A build or test is a function of its
   inputs, including clock, randomness and thread schedule, so any failure can
   be replayed.

## 2. Compatibility levels

| Level | Meaning |
|-------|---------|
| C0 Store | Uses the `/nix/store` layout, the NAR format and narinfo signatures; substitutes from `cache.nixos.org` |
| C1 Derivations | Reads and writes `.drv` files; drvPath/outPath identical to CppNix |
| C2 Consume nixpkgs | Evaluates nixpkgs to bit-identical derivations (the Nix language and its builtins) |
| C2f Consume flakes | Flake references (`github:`, `git+`, `path:`, `tarball`, registry), `flake.lock` with identical narHash and lock semantics, the `outputs` schema, `follows` |
| C3 Typed nixpkgs | Typed signatures for nixpkgs packages and `lib` |
| C4 Author | New packages and flakes in the typed language that depend on nixpkgs |

The derivation (C1) is the stable interface between the two worlds. Because
S1 says this replaces Nix, C2 must eventually be *our own* evaluator. In early
milestones, CppNix can stand in for it and serve as the reference
implementation.

## 3. Goals (measurable)

- **G1. nixpkgs parity.** The share of jobset attributes whose drvPath matches
  CppNix, for a pinned nixpkgs revision. Targets: 100% on a smoke set, then
  ≥ 99%.
  - Oracles: `rhizo drv check --closure` for C1, and the `outpaths.nix`
    harness that jinx uses for C2 (§10).
- **G2. Agent interface.** `--json` on every command, with a versioned schema.
  Diagnostics have stable codes, source spans and machine-applicable fixes.
  There is an MCP server.
- **G3. Plan before apply.** Every state change has a plan (what is fetched or
  built, sizes, closure diff, effects needing approval), and the change is
  applied by plan ID.
  - A plan is a *frontier*: anything that is only known at build time (dynamic
    derivations, import-from-derivation) is shown as an explicit "expands
    later" node, not hidden.
- **G4. Typing.** Static checking for authored code. Gradual typing with
  contracts at the nixpkgs boundary.
- **G5. Explicit effects.** Fetches, import-from-derivation and impurities are
  declared and visible in plans.
  - Effects at evaluation time, if allowed at all, run as deterministic runs
    keyed by their inputs (compare `builtins.run { program; args; epoch; seed; }`
    from Rewind).
- **G6. Fast feedback.** Re-type-checking takes less than 200 ms, and
  evaluation is cached by content address.
  - Cache-existence queries are batched, never one round trip per path.
- **G7. Explainability.** Queries answer "why is X in the closure", "what
  rebuilds if Y changes" and "what provides `rg`".
  - "What provides" can use Hydra's `.ls` file listings without any
    evaluation (§10, omnibin).
- **G8. Replayable runs.** Any build or test can be run deterministically and
  replayed or bisected to the step where it failed (via D6).
  - The builder environment is declared: an explicit `/bin/sh` policy and no
    implicit host paths. The sandbox configuration, builder kind and Rewind
    version go into provenance, though not into the drvPath, which would
    break cache sharing.
- **G9. Minimal core.** A line-count and dependency budget for the core,
  reviewed at every milestone. The target is a core that one person can read
  in a weekend.
  - Current count: about 3,500 lines in `rhizo-core` (including its unit
    tests) with one dependency (`sha2`). `rhizo-cache` has about 500 lines
    and four direct dependencies (`ureq`/`rustls` with `ring`,
    `ed25519-dalek`, `ruzstd`, `lzma-rust2`), all pure Rust except `ring`. Its
    network and crypto dependencies are kept out of the core on purpose.
    `rhizo-build` has about 2,650 lines, no new crates, and one runtime
    tool (bubblewrap).

## 4. Non-goals (for now)

- NixOS system configuration and the module system (S3).
- Non-Linux hosts.
- A fork of nixpkgs.
- Relocatable stores (a store prefix other than `/nix/store`), because C0 and
  C1 parity require `/nix/store`. Revisit later (§10, relocatable
  derivations).
- Requiring content-addressed or dynamic derivations. We may support them, but
  nothing depends on them.

## 5. Agent-first requirements

- Structured I/O, streamed build events, and exit codes with defined meanings.
- A small, regular surface language, with a canonical formatter.
- The dependency and closure graph exposed as an API.
- Capability-scoped permissions: agents can evaluate, plan and build freely,
  but applying or running GC needs approval.
- One-step undo, typed search, and self-describing schemas and docs.

## 6. Change-based consistency on Git (S4)

What we want from Pijul is that a *change* has an identity and is consistent on
its own, independent of where it sits in history. We approximate that in Git:

- Every commit builds and passes tests on its own. CI runs
  `scripts/check-commits` over each pull request, not only the tip.
- Each change carries a stable `Change-Id:` trailer, added by
  `.githooks/commit-msg` (enable it with `git config core.hooksPath .githooks`).
  The ID survives rebases and cherry-picks. `git patch-id` serves as a
  content-level cross-check.
- History is linear (rebase, no merge commits) and changes are small and
  atomic.
- The same idea is applied *inside* the tool: lockfile updates and generations
  are recorded as discrete, content-addressed changes that can be reverted.
  - For mechanical edits, record the *command* as well as the diff, so the
    change can be replayed on a new base (compare drvcs, §10).

## 7. Key decisions

### D1 [DECIDED] Implementation language: Rust

Reasons:
- Rewind (`rewind-core`) is Rust and can be linked as a library.
- The systems ecosystem (sandboxing, HTTP, async I/O) is mature.
- Agents are fluent in Rust.

We wrote our own core rather than depending on Snix's `nix-compat`. The
crates.io release of `nix-compat` is only a `0.0.0-pre` placeholder, and the
code we need turned out to be about 1,000 lines. Snix stays a reference.

Lean 4 was considered for proofs (GC safety, closure invariants, type
soundness). It could come back later as a *specification and model* that the
Rust code is differential-tested against, but not as the implementation.
Blood was set aside for now because it is pre-alpha.

### D2 [DECIDED] Surface language: a typed subset of Nix

Authored code is Nix, restricted to what we can type, with a static checker of
our own in Rust. Everything outside the subset (nixpkgs) is gradually typed.
Decided on 2026-12-28 after writing the same small package library in each
candidate and planting mistakes in code that never runs.

- **One language instead of two.** M6 needs a Nix parser and evaluator anyway,
  so this adds only a checker. Authored code calls nixpkgs functions
  (`overrideAttrs`, `callPackage`) directly, with no bridge between languages.
- **What it costs:** Nix's quirks stay, and the fixed points of nixpkgs have to
  be typed: 77% of the 22,721 `by-name` packages use `finalAttrs`. About 11%
  use `with` on something other than `lib`, which the subset would exclude
  (both counted by a rough text search).
- **Progress:** the parser (`rhizo-nix`) gives the same syntax tree as
  `nix-instantiate --parse` for every `.nix` file in nixpkgs, and for about 290
  corner cases. A test compares them.
- **Types are comments** that start with `#:`, on the lines above what they
  describe, so every file stays plain Nix that CppNix, editors and `nixfmt`
  accept, and nothing is compiled away:

  ```nix
  #: { name : String, script : String, doCheck? : Bool } -> Drv
  mkTool = { name, script, doCheck ? true }: ...
  ```

  Not inside a line: `nixfmt` turns `/*: Int */` into `# : Int`. A `#:` comment
  that isn't a type, or describes nothing, is an error, so that a typo cannot
  switch checking off. `lib` in nixpkgs has 396 `# Type` sections in its
  documentation to start its signatures from.
- **An error is surely wrong.** What `rhizo check` calls an error makes Nix fail if
  it gets there, or breaks the types that the file itself declares. What may be
  right is a hint, and doesn't make the check fail. If an error turns out to be
  one that Nix accepts, that is a bug in rhizo.
- **Prototype: passed.** The test was to catch a misspelt argument, a wrong
  type, an unknown system, and a misspelt package both in code and inside a
  string, and to type one real `finalAttrs` package, in not much more than
  about 4,000 lines. `rhizo check` does all of it (`hello`, `ripgrep` and `jq`
  are the packages) in about 4,100 lines including the parser. See M3.

| Rejected | Why |
|----------|-----|
| Nickel 1.18 | It does check annotated code statically, and a package written in it was built through `rhizo drv add`. But symbolic strings, which would track dependencies, don't pass the static checker when they mix text and packages; we found no way to type optional arguments or merging; a record of 20,000 packages overflowed the checker's default stack; and Nix can only be imported as plain data |
| Typed Starlark (`starlark-rust` 0.14) | Fast and embeddable, but it misses a wrong enum value, and it brings about 150 crates |
| TypeScript 7 | The best checker of these, but it is a Go program that rhizo can't embed, and it doesn't restrict side effects |
| A new language | The same checker, plus an evaluator of its own and a bridge to nixpkgs |

Prior art: tix, TypeNix (Nix on the TypeScript checker, types in comments) and
tynix (a Haskell compiler from typed Nix to Nix). See §10.

### D3 Evaluating nixpkgs

Delegate to CppNix first, then build our own evaluator, differential-tested
against CppNix on the jobset (G1). Our own evaluator is required by S1.

jinx shows that a from-scratch evaluator can reach exact parity: 229,063
nixpkgs attributes, none differing. Its approach, compiling the Nix AST rather
than interpreting it, is a template for M6.

Shortcut before our own evaluator exists: an output-path index per nixpkgs
revision, built from Hydra's `store-paths.xz`, maps (attribute, version) to a
store path. That gives cache hits and lookups with no evaluation (compare
nixpkgs-multiverse's fast mode).

### D5 Store

Share `/nix/store` (the layout and signatures needed for C0 and cache hits), but
run our own store database and daemon eventually (S1). Early milestones can talk
to `nix-daemon`.

- **The substituter is three functions:** `nix-cache-info`, `<hash>.narinfo`,
  and the NAR at the narinfo's URL. The signature covers only StorePath,
  NarHash, NarSize and References, so the transport is untrusted and the NAR
  hash is verified after decompression. Other backends (OCI, Git, a remote
  CAS) fit behind the same three calls.
- **Don't rely on `Deriver`:** an output can come from many `.drv` files, and
  the one recorded may exist nowhere.

### D6 Deterministic execution: Rewind VM

[Rewind VM](https://rewindvm.dev/) (by fzakaria, MIT-licensed engine, Rust)
runs a Nix build or command in a single-vCPU KVM VM with a patched guest kernel.
Interrupts, time and randomness are controlled, so a run is a function of its
inputs. It keeps content-addressed keyframes (BLAKE3 + zstd) every quarter
second of guest work. You can seek to any step, fork it with a different
schedule, and use `rewind check` to find the step that decides a flaky
outcome. Its virtual clock skips idle time: the `atd` NixOS test takes about
5 s instead of about 102 s under QEMU.

How it fits:
- **Builder backend.** It sits behind a pluggable `Builder` interface:
  - `sandbox`: Linux namespaces, fast, multi-core. This is the default.
  - `rewind`: deterministic and replayable, used for verification, flaky
    builds and agent debugging.
- **The run ID becomes part of provenance.** It hashes the derivation plus the
  clock, seed and schedule.
- **Test runner** for service or VM tests, using the virtual clock.
- **Agent debugging.** An agent can scrub to the failing step and inspect files
  and processes, or open a shell or gdb there, instead of rebuilding.
- **Reproducibility reports.** `rewind blame` names the process that wrote the
  first differing byte. Combined with comparing output hashes against the
  cache, that answers "why isn't this build bit-reproducible" automatically.

Limits: x86_64 Linux with KVM only, one vCPU (big builds are slow), no network
apart from loopback (fine for builds; fixed-output fetches stay outside), and
it needs a patched kernel. Results are reproducible only for the same Rewind
version and CPU vendor. The desktop app is proprietary; the engine and CLI are
MIT.

In use for our own tests: `scripts/schedules` runs the tests of threads and
processes under 64 thread schedules, and CI runs it when that code changes and
once a week (GitHub's x86_64 runners have KVM). As a check of the tool, we gave
it the old way of cancelling a build, which left processes behind only on a
busy machine: 8 schedules were enough, and it named the step (3803) where a
thread switch decides it.

Open questions: link `rewind-core` as a library or shell out to it? Should
"reproducible" mean bit-identical outputs *and* an identical run ID?

### D7 [DECIDE] Flakes (S8)

Flakes are the entry point and the unit of distribution. What has to match
Nix exactly:
- Flake reference parsing and the registry.
- `fetchTree` for each input type, giving the same narHash and `lastModified`.
- `flake.lock` format and resolution: `follows`, overrides, and when an
  update happens.
- The `outputs` schema: `packages`, `devShells`, `checks`, `apps`,
  `formatter`, and so on.

Open:
- **Can a flake's `outputs` be written in the typed surface language?** One
  option is a `flake.nix` stub that imports a typed file, which stays
  compatible with CppNix. Another is a native typed manifest that rhizo
  understands, with a generated `flake.nix` for compatibility.
- **Typed flake outputs:** use the output schema as the first typed interface,
  since `packages.<system>.<name>` is a derivation and `devShells` the same.
- **`follows` safety:** a `follows` can silently swap an input's dependency.
  `rhizo flake follows` lists those that differ from what is locked upstream
  (§10, "How safe is follows?"). Open: show the effect in plans.

## 8. Milestones

- **M0. Foundations.** Repository, CI that checks every commit, a
  differential-test harness against CppNix, and the JSON diagnostic schema.
  - Done: repository, flake with dev shell and package, Change-Id hook, parity
    tests, and CI (`.github/workflows/ci.yml`), which runs
    `scripts/check-commits` over every commit of a push or pull request. A
    skipped test fails it, since `cargo test` reports those as passed.
  - Done: the JSON schema (G2). `rhizo schema` prints a versioned JSON Schema
    of every line each command prints with `--json`. A test runs the commands,
    checks every line, and fails if a kind of line in the schema is never
    printed.
  - Done: auditing. `scripts/audit` checks dependencies against RustSec, their
    licences and sources (`deny.toml`, cargo-deny), and the CI workflows
    (zizmor), and writes a CycloneDX SBOM. It is no gate: CI runs it on every
    push and once a week, because advisories appear without a change here. The
    first run found RUSTSEC-2026-0344 in `ruzstd`. The binary carries the list
    of its own crates (cargo-auditable), so `cargo audit bin` works on it.
- **M1. Store and derivations (C0, C1).**
  - Done:
    - Nix base 32, store paths (text, source, output, fixed output), NAR
      serialization and hashing.
    - ATerm parse and print, hashing modulo fixed outputs, output paths.
    - `rhizo drv check --closure` passes on 100% of the closures of `hello`
      (621 derivations), `python3`, `git`, `ripgrep`, `ghc`, `firefox` (3,474)
      and `texliveMedium` (5,171).
    - `rhizo drv add` writes derivations from JSON, in the format of `nix
      derivation show`, to a store root, computing the output paths. This is
      how a frontend other than Nix's evaluator (M3) can write derivations;
      `rhizo build` builds them. All derivations behind `hello` come out byte
      for byte the same after a round trip through Nix's JSON.
    - The NAR hash of a 219 MB nixpkgs source tree matches Nix's database.
    - NAR unpacking into canonical store form (read-only, mtime 1). It rejects
      `..` and `/` in names, unsorted or duplicate entries, nonzero padding,
      oversized tokens and trailing data.
    - narinfo parsing, the signing fingerprint, and ed25519 verification
      against `cache.nixos.org-1`.
    - `rhizo substitute --store-root=DIR [--dry-run] [--json]`: a plan step
      (closure, signers, sizes) and then an apply step. Paths are installed
      dependencies-first, each one atomically (temporary directory, then
      verify the NAR hash, then rename, then write the validity record), so
      the valid set stays closed under references.
      - Caches: `https://` and `file://`. Compression: zstd, xz or none,
        decoded in pure Rust.
      - Downloads run 8 at a time (`git`, 87 paths: 4.4 s instead of 10.7 s).
        Only installing waits for references.
    - Results:
      - `hello` (5 paths, 8.7 MiB) and `python3` (23 paths, 72 MiB in 15 s)
        come from cache.nixos.org and run with *only* the rhizo store
        mounted at `/nix/store`.
      - Tests use caches written by `nix copy` (xz, zstd, none) with
        freshly generated keys, and check that tampered NARs and untrusted
        signers are rejected.
  - Open:
    - A store root at `/nix/store` itself, which needs our own daemon (M7).
      Until then, a store root is a chroot-style directory.
- **M2. Consume nixpkgs and flakes by delegation.** `rhizo build nixpkgs#hello
  --json` with plan and apply, the closure query API, `flake.lock` reading,
  and the output-path index shortcut.
  - Done: `rhizo build --store-root=DIR [--dry-run] [--json] [--rebuild]
    <installable>...` (`rhizo-build`, about 1,350 lines).
    - **Evaluation:** delegated to the host's `nix eval`. Default outputs
      follow `meta.outputsToInstall`; `^out,dev` and `.drv` paths are also
      accepted.
    - **Planning:** every needed output is marked present, substitute,
      import from the host store (sources nobody uploaded), or build. Inputs
      are recursed through, and the plan is printed before anything runs.
    - **Sandbox:** bubblewrap (S9, below). It matches Nix's: uid 1000,
      gid 100, `localhost`, `/build`, a synthetic `/etc`, the same busybox
      at `/bin/sh`, and only the declared input closure (plus the shell's)
      in `/nix/store`. Only fixed outputs get the network.
    - **Environment:** built the way Nix's `initEnv` does it, including
      `passAsFile`, `NIX_OUTPUT_CHECKED`, `impureEnvVars` and
      `__structuredAttrs` (`.attrs.json` and `.attrs.sh` generated by Nix's
      rules).
    - **`exportReferencesGraph`:** both forms, the files that
      `nix-store --load-db` reads and the `.attrs.json` attributes.
      nixpkgs' `closureInfo` comes out identical to Nix's.
    - **Failure:** the first failed build stops the others, as in Nix.
    - **Refusals:** a derivation for another system, or one that needs a
      system feature the host's Nix doesn't offer, is refused while planning,
      as Nix does. (Until 2026-12-27 rhizo ran such builders anyway.)
    - **`builtin:fetchurl`** (what `<nix/fetchurl.nix>` and nixpkgs' bootstrap
      use) is built in, `unpack` and `executable` included.
    - **Concurrency:** steps run as soon as what they need is valid, over a
      small dependency scheduler (`rhizo-core::tasks`): downloads in
      parallel, and `--jobs` builds at a time. After a failure nothing new
      starts, and running builds are waited for.
    - **After the build:** outputs are canonicalized and fixed-output
      hashes checked (sha256, sha512, and the old sha1 and md5). References are found by scanning the
      NAR for hash parts of the declared inputs and outputs. Like Nix, the
      sandbox shell is mounted but not scanned for. Each output gets a
      provenance record (sandbox tool, `/bin/sh`, cores).
    - **Results:**
      - nixpkgs `hello` built from source by rhizo (64 dependencies
        substituted; configure, compile and test run in 15 s) is
        **bit-identical to cache.nixos.org's build**, with the same NAR
        hash and references.
      - Probe derivations (multiple outputs, `passAsFile`, an input
        derivation chain, input sources, structured attributes read by
        bash) build bit-identical to the host Nix's builds, with identical
        references.
      - Wrong fixed-output hashes and failing builders are reported with
        stable codes and a log tail.
  - Done: `flake.lock` reading (C2f), with `rhizo flake inputs [--json]`
    (`rhizo-core::flake_lock`). Nothing is evaluated or fetched.
    - **Lock files:** versions 5 to 7. `follows` is resolved from the root,
      as Nix's `findInput` does, with cycle detection.
    - **For each locked input:** its store path (from `narHash`), and the
      URL Nix prints for it.
    - **Duplicates:** sources locked at more than one version are flagged,
      such as two nixpkgs revisions: the `follows` safety question from
      §10.
    - **Checked against Nix:**
      - A Nix-locked test flake with direct, nested and transitive
        `follows`, `follows = ""` and a non-flake input. Every input path
        resolves to the store path `builtins.getFlake` gives it, and the
        tree of direct inputs equals `nix flake archive --json --dry-run`.
      - URLs equal `builtins.flakeRefToString` for 15 cases: github,
        gitlab, sourcehut, git, path, tarball, file and indirect, with
        escaping, existing queries, and the attributes Nix drops.
  - Done: closure queries (G7), `rhizo closure`, `rhizo why` and
    `rhizo diff`, over the reference graph in `rhizo-core::graph`.
    - **Sources:** metadata comes from a store root, the host store (one
      batched `nix path-info` per layer) or the binary cache, asked in that
      order. Only narinfos are downloaded, so an uninstalled package's
      closure can be explored.
    - **Queries:**
      - closure and closure size;
      - a shortest reference chain to a path or package name, plus its
        direct referrers;
      - the size each path *adds*: what leaves the closure without it, from
        the dominator tree;
      - a closure diff by package name: added, removed, changed versions,
        and rebuilt with the same version.
    - **Checked against Nix:** the closure, its size and the referrers match
      `nix-store -qR`, `nix path-info -S` and `nix-store -q --referrers`.
      Added sizes are checked against a brute-force run of their
      definition. Package and version split like `builtins.parseDrvName` on
      20,000 store names.
    - **Batched narinfo fetching** (G6): 16 requests in flight per
      breadth-first layer. This also speeds up `substitute` and `build`
      plans: planning firefox (311 paths) went from 30 s to 6 s.
  - Done: the output-path index (D3), `rhizo index` and `rhizo lookup`
    (`rhizo-build::index`).
    - **One evaluation per locked flake,** cached in `~/.cache/rhizo/index`
      under a hash of the flake and all that its inputs are. It uses the
      flake's own `packages` and `legacyPackages`, so an entry is what
      `nixpkgs#attr` means.
    - **Which sets are entered:** those Nix enters (`recurseForDerivations`),
      and at the top level also those marked explicitly not to be, such as
      `python3Packages`, `rPackages` and `emacsPackages`. Copies of the whole
      package set (`pkgsStatic`, `buildPackages`) are left out.
    - **In chunks:** a single process needs more than 16 GB for nixpkgs. So
      processes evaluate 1,000 attributes each (up to 2 GiB), and answer with
      a package's outputs or with the names in a set of packages, which become
      chunks of their own. It takes 5 minutes with 4 processes, and the file
      is 18 MB. (With `nix`, before M6, it took 4.)
    - **Entries** are a package's outputs, or "refused" (unfree, broken,
      insecure: whatever makes `drvPath` throw), or "failed" with the error,
      for what Nix code cannot catch.
    - **Lookups** go from attribute to store paths and back in about 0.1 s.
    - **Closure queries use it** when the flake has an index, and evaluate
      otherwise: `rhizo closure nixpkgs#firefox` takes 4 s instead of 20 s.
      `rhizo build` still evaluates, because it needs the `.drv` files.
    - **Result** (nixpkgs-unstable dc6ea02, x86_64-linux): 170,613
      attributes, of which 140,715 have paths, 29,898 are refused and none
      failed. Of the 166,148 distinct outputs, 102,887 are in the channel's
      `store-paths.xz` for the same revision; most of the rest are
      `rPackages` and `emacsPackages`, which that Hydra jobset doesn't build.
    - **Checked against Nix:** a random sample of 50 attributes (10 of them
      refused) equals `nix eval`. The tests compare every entry of a small
      flake, and a sample of nixpkgs.
    - **Not needed after all:** `packages.json.br` and `store-paths.xz` don't
      map attributes to paths.
    - **`rhizo search <word>...`** (G7) finds packages by name, main program
      and description in 0.2 s: `rhizo search rg` has ripgrep first. For that,
      the index also has what each package says about itself (28 MB in all,
      and 13 minutes to build next to other work). The output paths came out
      the same as before for all 170,614 attributes.
  - Done: `rhizo provides <file>...` (G7), "what provides `rg`", from Hydra's
    lists of files (`.ls`), in 0.2 s. `rhizo index --files` gets those for
    57,190 paths in 84 s and keeps a million names of programs, libraries,
    headers, pkg-config and CMake files (44 MB). Left out are sets of more than
    3,000 packages (Python, Haskell, R, TeX, …). The cache has no list for
    3,220 paths, most of which it doesn't have at all; about 2 in 1,000 lists
    are compressed with Brotli, which rhizo doesn't read. The lists aren't
    signed, so they are only good for finding something.
  - Done: `rhizo rebuilds <installable>... <path-or-name>` (G7), "what
    rebuilds if Y changes", over the derivation graph
    (`rhizo-core::drv_graph`).
    - It lists the derivations to build again in build order, each with the
      input that causes it and its depth: how many builds must come one
      after another before it.
    - A change stops at fixed outputs: a tarball stays the same when the
      `curl` that downloads it changes.
    - **Checked against Nix:** the test changes each node of a small graph in
      turn and compares output paths. In nixpkgs, overriding `zlib` with an
      overlay changes 431 of the 1,252 derivations behind `git`, and exactly
      those 431 are predicted.
  - Done: `rhizo module rdeps <option> [<path>...]` (G7), which modules and
    tests of NixOS set or read an option, or name it in a rename. It follows
    `config` and the sets of a module through the names of a file (the module
    `uses` in `rhizo-nix`), without evaluating: 4,289 files take 0.03 s.
    - Compared with what the module system says with every `enable` of NixOS
      turned on, for each of 1,569 sets below `services`: of 443 modules that
      set something there, it finds 433. Two of the others are only named
      differently, and eight set it through another file. It finds 728 more, in
      conditions that were not true; 40 of them were looked at, and all are
      right.
    - Not found: names that are computed, and functions of other files.
  - Done: `rhizo module list`, the modules of NixOS with their options, whether
    they have a maintainer, what uses and tests them, and the errors that
    `check` finds in them. Filters combine: of 2,155 modules, 1,186 have no
    maintainer (`--unmaintained`), no test uses 952 (`--untested`), no
    module uses 1,763, or only others of those (`--unused`), and 38 have errors
    (`--errors`). The first three together give 473, eleven with errors; none of
    these has a maintainer according to the module system. All modules take
    2.4 seconds. 46 have no options that can be seen, so what uses them isn't
    known.
  - Open:
    - Index: sets that nixpkgs marks in no way (`pypy3Packages`,
      `linuxPackages_6_18`, `coqPackages_9_1`) are not in it and still need
      evaluation. Showing whether Hydra built a path, from `store-paths.xz`,
      is not done.
    - The `uid-range` and `recursive-nix` system features, and the builtin
      builders other than `builtin:fetchurl` (`buildenv`, `unpack-channel`).
    - `/dev/kvm` in the sandbox is untested: no machine with KVM so far.
- **M3. Surface language MVP (C4).** Type checker and compile-to-derivation;
  package a tool on top of nixpkgs' `stdenv`, exposed as a flake output.
  - Done: the prototype of the checker, `rhizo check` (D2). Types flow both
    ways, records can be open or closed, functions can be generic, conditions
    such as `x != null` and `x ? a` narrow types, and `finalAttrs` has the type
    of the set it is about. What has no type is `Any` and passes.
    - `nixpkgs.types` types all builtins (a test compares their names with
      Nix's) and the parts of `lib`, `stdenv` and nixpkgs used most. All other
      names, those of each package's attributes included, come from the nixpkgs
      that is checked against, evaluated once. That goes for sets such as
      `python3Packages` too (260,000 names), also as the argument of
      `python3.withPackages`. What the packages in them have is not known.
    - **Types of `lib`** come from its documentation, where 383 comments have a
      `# Type`. Of the 188 for functions in `lib` itself that could be read, 149
      are in `nixpkgs.types`, next to 59 written by hand. They were tried in Nix
      first: 39 were left out, since they don't hold or couldn't be tried, and for
      about a third of the rest Nix takes more than they say. They aren't read from the nixpkgs that is checked against,
      since nobody would have tried those.
    - **Types are checked** by three tests: Nix has to refuse the arguments that
      they don't allow (see below), what functions give has to be of the type that
      they name (2,000 calls of `lib` and `builtins`), and the 204 types of `lib`
      that are also documented have to agree with that. Calls found five results
      that were wrong, such as that of `lib.mod`, which is a float for floats;
      the documentation has the same mistake. Not tried: ten builtins that fetch
      or make derivations, and functions that aren't in `lib` or `builtins`.
    - `import ./x.nix` and `callPackage ./x.nix { … }` have the type that the
      file declares, or else the one that the checker finds, and paths that lead
      nowhere give hints. Named types belong to their file, and others take them
      with `#: import Name from ./types.nix`. `flake.nix` is checked as a flake.
    - A file without types only gets errors for what is wrong whatever the
      values are. A file with types also gets those for what may be null or
      missing, and may use `with` only on `lib`.
    - `A & B` extends a set type, which is how the builders' arguments
      (`buildGoModule`, `buildRustPackage`, …) are described.
    - **Errors and hints** (D2) in a nixpkgs of 2026-12: the 22,973 `by-name`
      packages have 22 errors, in branches that nobody takes, and 31 hints:
      typos that Nix ignores (`cmakeFlag`, `subPackage`, `executable`,
      `postFixUp`, and `ldFlags` for `ldflags` in five packages), and values
      that work but have another type than the rest of nixpkgs uses.
      - To see that errors are right, a test gives the functions of `lib` and
        `builtins` that have a type arguments of other types, over 2,000 calls.
        Nix accepts some in five functions, for which they are hints,
        as they are for `writeText` and `runCommand`. The other functions of
        `pkgs` take sets. Of those, arguments that end up as variables of a
        build only give hints, except for lists of inputs, which `stdenv`
        checks. That wasn't tried for each.
    - **What it catches:** of 3,976 mistakes planted in those packages, 3,942.
    - **Fixes** (G2): `check --fix` corrects misspelt names where only one other
      is close. Of 2,726 planted mistakes in names it corrects 2,617, and
      makes 2 worse. The JSON output has the same fixes.
    - **`rhizo lsp`** is a language server: editors show the errors of `check`
      as one types, the type of a name, and the names that could be somewhere
      (packages, attributes, a builder's arguments), apply fixes, and go to
      where a name is defined. A check takes 2 to 20 ms.
    - **Packages of other sets** are checked with what the `callPackage` of
      their set gives (`PythonPackage`, `OcamlPackage`, … and `ScopePackage` for
      a set that isn't known). All 10,947 files in `python-modules` and
      `ocaml-modules` take 35 seconds, and have one error and 12 hints, most of
      them for mistakes such as `buildInput`, `doChecks` and `pypriject`.
    - **Which set a `package.nix` is for** goes by its directory: components of
      Home Assistant, plugins of NetBox and pretix, the BSDs, CUDA, Emacs and
      the parts of Nix. The names in those sets come from the nixpkgs, as all
      others do. Of sets that can't be listed from outside (plugins of Packer,
      OpenBao, Pulumi and PostgreSQL), and other places in nixpkgs that aren't
      known, missing names aren't reported. Neither are those that a
      `default.nix` or `flake.nix` next to the file or above it gives, as in
      `callPackage ./package.nix { version = "1"; }`. All of `pkgs` had 1,130 errors
      about arguments that are no package, nearly all false alarms, and has
      none now. Of 496 names misspelt in files of the known places, all are
      noticed.
    - **Smaller builders** have types too: Dune, Perl, Bundler, Mix, Rebar,
      Dart, Flutter, Crystal, Composer, KDE, Home Assistant components,
      AppImages, and the usual functions of `testers`. Of 522 typos planted in
      their arguments, 436 are noticed, where it was 11 before; the rest are
      nearly all in names of up to four letters, which are too close to other
      names. The 759 files in `ocaml-modules` and the 432 of KDE have no errors.
    - **Builders of a few dozen packages each**: Coq, Rocq, Octave, Kodi, Nim,
      U-Boot, PECL, Tcl, Fish, Libretro, Yazi, mpv and MELPA, and those that
      people use in their own flakes: `buildVimPlugin`, `mkTmuxPlugin` and
      `buildVscodeMarketplaceExtension`. Of 1,957 typos planted in the arguments
      of such calls, 1,613 are noticed, where it was 223 before. The 593 files
      of these sets have no errors.
    - A file is checked against the nixpkgs in the nearest `flake.lock` above
      it, unless `--nixpkgs` names one. A file of a nixpkgs is checked against
      that one as it is now, with changes that Git doesn't know yet. It is
      evaluated in place, since copying and hashing it takes 13 seconds or
      more: one file takes 0.4 seconds, or 2 to 4 after a change to an option.
      Changed packages in `by-name` are looked at each time (0.5 seconds);
      other changes in `pkgs` and `lib` need a new list (15 seconds). The
      language server doesn't notice such changes until it is started again.
    - **Modules of NixOS** are checked against the options of their nixpkgs:
      the type of each option, what `config` has, and through `mkIf`, `mkMerge`
      and the like. The options are evaluated once for each version of nixpkgs
      (3 seconds) and only when a file needs them. In nixpkgs, the files in
      `module-list.nix` may only use options that exist; elsewhere, unknown ones
      are allowed unless they look misspelt. NixOS tests and the modules in a
      `nixosSystem` are checked too. All 2,155 modules take 2.5 seconds and
      have 46 errors and 5 hints, and 1,687 files of tests have 4 and 8. Of 1,879 typos planted in names that modules set,
      1,345 are noticed; most others are in names that the module chooses
      itself, such as that of a service. Of 1,423 lists that were replaced by
      their only element, 1,338 are.
    - **Packages named by `mkPackageOption`** are looked up. Of 1,350 uses in
      NixOS, eight name one that nixpkgs doesn't have, in seven modules, which so
      fail once they are enabled. Those that nixpkgs has removed but still has a
      message for (`soundmodem`) aren't found: `throw` looks the same as what
      is unfree or broken.
    - Not known to it: the options of Home Manager and nix-darwin, and what
      settings that are passed on to a program may contain.
  - Open:
    - **Missing names in 101 files of nixpkgs** aren't reported, since the set
      that calls them isn't known. (Found with a made-up name in each
      `package.nix`, without `pkgs/by-name/*/*/package.nix`; 85 more never had
      this check.) A name that looks like a misspelt one of nixpkgs could still
      be reported. The files, with those that had no false alarms before in
      brackets:
      - `pkgs/by-name`: `pa/packer/plugins` 33, `op/openbao/plugins` 23 (2),
        `pu/pulumi/plugins` 15 (5), `do/dolphin-emu/variants` 2,
        `ki/kicad/addons` 1 (1), `mi/micro/tests` 1 (1)
      - `pkgs/development/compilers`: `swift` 14 (12), `arocc` 1
      - `pkgs/servers`: `sql/postgresql` 5, `mail/mailman` 1 (1)
      - `pkgs/build-support`: `go/tests` 2 (2), `lake/test` 1 (1)
      - `pkgs/pkgs-lib/formats/json2x` 1 (1), `pkgs/test/auto-patchelf-hook` 1
    - Types for the options of Home Manager would work the same way as those of
      NixOS.
- **M4. Agent interface.** MCP server, capability-scoped apply, undo, typed
  search.
  - Done: `rhizo mcp`, an MCP server on stdin and stdout, in about 400 lines
    without a new crate. Every command with `--json` output is a tool, and
    runs as its own process, so the two cannot differ (a test compares the
    tools with the schema). Requests run concurrently and can be cancelled,
    which stops builders too. Also tried with the official Python client.
    - Cancelling stops the whole process tree before killing it. bwrap's
      `--die-with-parent` is not enough: a builder whose parents die while
      the sandbox is set up is orphaned and runs on. Ctrl-C on `rhizo build`
      still has that small gap.
    - A long result (a large closure or rebuild list) comes in parts: 200
      lines or 50 kB, with the last line and where to go on.
  - Done: whoever starts the server limits it. `--read-only` offers only the
    queries, and `--store-root`, `--cache` and `--trusted-key` fix those
    options for every call, so an agent cannot pick another store or trust
    another key.
  - Done: `rhizo sbom <installable>...`, CycloneDX 1.6 of a closure from its
    derivations: names, versions, sources with hashes, patches with the CVEs
    they are named after, and package URLs (`pkg:nix/nixpkgs/<attribute>`) if
    the index of that nixpkgs is there. For `git`: 84 packages besides itself,
    all with a source, 82 with a package URL, valid against the schema.
  - Done: plans have an ID (G3), a hash of what is copied, built and wanted,
    with which hashes and in which store root. `build` and `substitute` with
    `--plan=ID` do that or nothing (`plan.changed`), so what somebody approved
    is what happens. Until the ID is found to match, not even evaluation
    writes to the store root: what it has to build goes to rhizo's cache.
  - Later: what a package brings along in its sources (the vendored crates of
    Rust programs, Go and npm modules); licences, which only `meta` has; and
    `rhizo audit`, which looks packages up in a vulnerability database.
  - Done: `rhizo install`, `upgrade`, `remove`, `installed` and `undo`. A
    profile has a store root and a directory for the state after each change (a
    generation), which records the command, its predecessor, and the packages
    with the exact revision of their flakes. One link says which generation
    counts, so a change happens at once or not at all.
    - Programs are scripts that call `rhizo run` with a path in that store
      root, which takes 8 ms. They need neither root nor a daemon.
    - Installing has plans like `build`, and their ID depends on what is
      installed. If the profile changes while packages are built, installing
      fails instead of undoing that change.
    - `rhizo clean` removes old generations but never the current one, and the
      paths that only they need.
  - Open:
    - What packages have besides programs (manuals, completions, desktop
      files) isn't installed.
    - The plan of an upgrade says which versions of the installed packages
      change, but not what changes among their dependencies.
    - Finer capabilities. `--read-only` and the fixed options bound what
      rhizo does, but evaluating a caller's flake still lets Nix fetch into
      the host store, and build there for import-from-derivation.
- **M5. Rewind builder.** `build --deterministic`, replay, flaky-build
  bisection and reproducibility reports.
- **M6. Own evaluator (C2, C2f).** Driven by the G1 metric, including
  `fetchTree` and flake locking.
  - Progress: `rhizo-eval` gives the same `.drv` path as Nix 2.35.4 for every
    top-level package of nixpkgs (23,434; the 2,645 others are sets or refused
    by both), in about 1.2 times the CPU time. A test compares a sample of them and about 300 corner cases;
    an ignored one compares them all.
    - **It only reads.** Store paths are computed, and nothing is written or
      built.
    - **What Nix lets programs see is copied,** also where it is odd: `[ f ]`
      equals `[ f ]`, but `[ s.f ]` doesn't equal `[ s.f ]`. `builtins.match`
      follows the algorithm of libstdc++, which isn't what POSIX says.
    - **Flakes** evaluate from their `flake.lock`. The sources it names are
      fetched without Nix (GitHub, GitLab, SourceHut, tarballs, Git) into
      `~/.cache/rhizo/sources`, and must have the locked NAR hash. nixpkgs takes
      8 seconds from GitHub. Gzip, bzip2, tar and zip are our own code, about
      800 lines (G9).
    - **Private repositories** open with the `access-tokens` of `nix.conf`.
      The tokens are chosen as Nix does it, and stay with their server when it
      redirects. Seen working through this environment's own access to GitHub,
      not yet with a real token. Private servers and binary caches get the name
      and password from the `netrc` file, compared with what Nix sends.
    - **`rhizo flake lock`** writes `flake.lock`, byte for byte as Nix 2.35.4
      does: `follows`, overrides, relative inputs, updates of single inputs.
      Inputs only see the global registry, so a lock file doesn't depend on
      who makes it.
    - **A stale lock is an error.** Nix would lock changed inputs silently.
      Only for a flake that isn't on this computer, where nobody can fix the
      file, rhizo locks in memory, and says so.
    - **`rhizo eval`** prints values. For flakes in directories and Git trees,
      also with uncommitted changes, they are what `nix eval` gives.
    - **`rhizo build`, `closure`, `why`, `diff` and `rebuilds`** use it. A plan
      lists the sources that the evaluation refers to (`add`), and they go
      straight to the store root, so the host's store doesn't get them. What
      cannot be evaluated yet is left to `nix`, with a note.
    - **References that aren't locked** are resolved as Nix does: registries,
      branches, tags, and channels that redirect to a release. An answer counts
      for an hour. `rhizo eval nixpkgs#hello.drvPath` needs no `nix` at all,
      and takes 0.4 seconds once nixpkgs is there. GitHub's branches come from
      Git, not from its API, which refuses after 60 questions an hour.
      SourceHut is untested: its archives answered 502 on 2026-12-28.
    - **`rhizo index` and `check`** use it. The index of nixpkgs has the same
      output paths as the one that `nix` evaluated, for all 170,613 attributes.
    - **Import from derivation** builds with our own builder, in the store root
      of the build, or else in one in rhizo's cache. What the host's store has
      isn't built again. `readFile` keeps the references of what was built.
      `rhizo index` builds nothing.
    - **`rhizo clean`** removes sources, indexes and builds for evaluations
      from `~/.cache/rhizo` that weren't used for 30 days. It doesn't touch
      other store roots: those have no record yet of what is still wanted.
    - **Fetching in programs:** `getFlake`, `fetchTree`, `fetchGit` (which
      leaves out what `.gitattributes` keeps from exports), `fetchTarball` and
      `fetchurl` give what they give in Nix, in pure and impure evaluation, also
      for repositories with submodules. A flake gets its own with
      `inputs.self.submodules`.
    - **NixOS:** a system with Plasma, PostgreSQL, nginx and Docker gets the
      same derivation as from Nix, in about the same time (9 seconds).
    - **Memory** is about what Nix needs for firefox (410 MB), and nearly
      twice as much for a NixOS system: 1.5 GB, against 0.8 GB for Nix, or 1.05
      GB if Nix collects no garbage. So most of the difference is that our
      values are larger, and some is that values that refer to each other stay
      until the end. That matters for packages that recurse without end, such
      as `pkgsStatic.php`: 10 GB before the error, against 0.5 GB. As in Nix, `//`
      doesn't copy a large set, but puts the changes on top.
    - **Sets inside nixpkgs** agree too: 89,442 attributes of 23 sets, among
      them all of `python3Packages`, `haskellPackages` and `rPackages`.
    - **Nixpkgs for other platforms** too. Compared were all of `pkgsStatic`
      (16,282 packages are the same), `pkgsMusl` (23,425) and
      `pkgsCross.aarch64-multiplatform` (22,866). What Nix refuses there,
      rhizo refuses too. Only the nixpkgs manual differs in the last two.
  - Open:
    - Git LFS and signatures, Mercurial.
- **M7. Own builder sandbox and store database.** The Nix daemon is no longer
  needed (S1).
  - Done: `rhizo run` and `rhizo shell`, which also work without Nix.
    - What is built refers to `/nix/store`, but only root can write there. So
      bubblewrap gives the program mounts of its own, where a store root's
      paths are in `/nix/store`, on top of the host's if there is one. All
      else is as outside. The program is replaced by `exec`, so signals, the
      terminal and the exit code are its own.
    - The store root is rhizo's cache, where `rhizo clean` removes what
      wasn't used for a while.
    - **Checked against Nix:** the test compares which program runs, its
      arguments, output and exit code with `nix run`, for apps and for
      packages with `mainProgram`, `pname` or only a name.
    - **Without Nix:** a test runs where neither `nix` nor `/nix` exists, and
      evaluates nixpkgs, downloads, and builds. By hand, a package with 64
      dependencies worked there too. The settings are then Nix's defaults, and
      `/bin/sh` in the sandbox is the busybox that rhizo was built with.
  - Done: `rhizo develop`. As in Nix, a build that writes down its environment
    takes the place of the package's own. The test compares all variables,
    arrays and functions of the shell with those of `nix develop`, for
    `mkShell`, structured attributes, a package, and a derivation without
    `stdenv`. Not there: `--phase`, `--redirect`, and `nix print-dev-env`,
    whose paths only exist inside of rhizo's mounts.
  - Open: what is left to the host's Nix. `rhizo build` still asks it about
    its settings and store, if there is one.

## 9. Open questions

- D7: how a typed language and flakes meet.
- **Licence.** The repository is public but has none, so nobody else may use
  or change rhizo.
- Does "typed" need soundness guarantees? A Lean model of the type system could
  prove it, while the implementation stays in Rust.

## 10. Prior art

### Ideas (mostly fzakaria.com)

Taken from a survey of 93 posts. All posts are on https://fzakaria.com.

| Topic | Post or repository | Takeaway for rhizo |
|-------|--------------------|--------------------|
| Nix evaluator with exact parity | `2026/10/12/nixpkgs-for-the-frontend-impaired`, github.com/fzakaria/jinx | 229,063/231,777 attributes identical, 0 differing; 2.5–5x slower. Harness and approach for M6 |
| Minimal substituter | `2026/09/11/a-nix-store-is-three-functions`, `2021/08/12/a-nix-binary-cache-specification`, github.com/fzakaria/nix-http-binary-cache-api-spec | D5 |
| Minimal builder | `2026/06/21/nix-build-in-under-100-lines` | Executor specification for M7; its omissions are the real work |
| Derivation hashing by hand | `2025/03/28/what-s-in-a-nix-store-path`, `2025/03/23/nix-derivations-by-hand`, `2025/10/29/nix-derivation-madness` | M1 test vectors |
| Output-path index | `2026/08/14/nixpkgs-multiverse-fast-mode`, github.com/fzakaria/nixpkgs-multiverse, github.com/fzakaria/omnibin | D3 shortcut, G7 |
| Sandbox as a hidden input | `2026/07/30/the-nix-sandbox-is-a-hidden-input` | G8 declared builder environment |
| Dynamic derivations and plans | `2026/09/20/a-build-graph-that-rolls-dice`, `2025/03/10/an-early-look-at-nix-dynamic-derivations` | G3 frontier plans |
| Deterministic effects at evaluation time | `2026/12/12/poor-mans-dynamic-derivations`, `2026/11/09/what-if-every-nix-build-were-bit-reproducible` | G5 |
| Rewind internals | `2026/10/24/dafuq-is-a-deterministic-vm`, `2026/11/01/a-clock-made-of-branches`, `2026/12/17/deterministic-preemption-in-rewind`, `2026/10/23/who-wrote-this-byte` | D6 |
| Recorded builds become build graphs | `2026/11/18/build-systems-a-la-trace`, `2026/11/20/genrules-all-the-way-down`, `2026/12/21/minifying-nix-builds-with-partial-evaluation` | Later: speed up builds by partial evaluation |
| Store as a layout agreement; REAPI mapping | `2026/10/17/one-store-two-frontends`, `2026/11/06/the-intensional-model-in-disguise` | D5 store database design |
| Guix derivations in Nix | `2026/06/05/the-guix-nix-abomination-leveraging-guix-derivations-in-nix`, github.com/fzakaria/guix-transfer | Derivations as the shared interface |
| Relocatable store | `2026/06/08/relocatable-derivations`, `2026/06/21/nix-needs-relocatable-binaries` | Non-goal for now |
| `follows` safety | `2026/08/31/how-safe-is-follows` | D7 |
| Software built for Nix | `2026/12/04/software-purpose-built-for-nix`, `2026/12/03/stop-linking-by-symbol` | Later: precompute lookups at build time |
| Functional VCS (drvcs) | `2026/12/14/a-purely-functional-version-control-system` | §6: record commands for replay |
| Agents and languages | `2026/11/27/programming-languages-are-for-humans`, `2026/11/28/keep-it-ssa-stupid`, `2026/10/28/reading-the-code-is-the-hard-part` | D2 |

### Tools that do some of the same

Searched for on 2027-01-01. Only what is marked with * was run, the rest is from
descriptions. Much of rhizo exists elsewhere in parts, so what is said to be new
about it should be checked against these first.

| Topic | Tools | Compared with rhizo |
|-------|-------|---------------------|
| Nix without Nix | [jdix](https://github.com/jdx/jdix) | The closest: evaluator, store and builder in Rust, without Nix, root, a daemon or `/nix`. Also on macOS |
| Parts of Nix in Rust | [Snix](https://snix.dev), a fork of Tvix; [iets](https://github.com/numtide/iets) | Snix is made of parts to build on. iets evaluates fast, and builds on a Nix daemon or a remote builder |
| Types for Nix | [tix](https://github.com/JRMurr/tix)*, [TypeNix](https://github.com/ryanrasti/typenix), [tynix](https://github.com/ubugeeei-prod/tynix), [ptyx](https://github.com/thufschmitt/ptyx) | tix infers types from how values are used, and knows the options of NixOS and Home Manager. See below |
| Editors and linters | [nixd](https://github.com/nix-community/nixd), [nil](https://github.com/oxalica/nil), [statix](https://github.com/oppiliappan/statix), [nixpkgs-vet](https://github.com/NixOS/nixpkgs-vet) | Not compared with `rhizo check` yet |
| Evaluating many things | [nix-eval-jobs](https://github.com/NixOS/nix-eval-jobs)* | Finds modules that fail once they are enabled, but not mistakes in what only some settings reach |
| Graphs of modules | [NixoScope](https://github.com/giomf/NixoScope), [optgraph](https://github.com/ilqqy/optgraph) | Of one configuration. `rhizo module` is about all of nixpkgs |
| What changed, what has a file, what is in it | nvd, dix, [nh](https://github.com/nix-community/nh); [nix-index](https://github.com/NixOS/nix-index); [sbomnix](https://github.com/tiiuae/sbomnix), [bombon](https://github.com/nikstur/bombon) | `rhizo diff`, `provides` and `sbom` |
| Nix for agents | [mcp-nixos](https://github.com/utensils/mcp-nixos), [nix-agent](https://github.com/JEFF7712/nix-agent) | `rhizo mcp` |

**tix** (dc1325b, with the types it generates) and `rhizo check` were run on all
modules of NixOS. Of the 42 errors that rhizo reports, tix has 10. It accepts names
that it doesn't know, of packages, options and functions in `lib`. It has 246
other reports for those files. Of about 80 that were looked at, most seem to be
false alarms, such as values that are only null where they aren't used, but two
are mistakes that rhizo misses (`rethinkdb`, `hostapd`).

**nix-eval-jobs** evaluated a system for each of 29 modules with errors that rhizo
reports, with the module enabled. 16 evaluate without an error, 9 need more
settings, and 4 fail because of a mistake. Of 46 others, one fails because of a
mistake that rhizo misses (`scollector`).
