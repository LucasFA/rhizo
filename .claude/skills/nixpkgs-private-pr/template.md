### What is wrong

<!-- What the user sees, then the line that causes it. Two or three sentences,
the wrong code, and the error itself. Number the parts if there are several. -->

`services.NAME.enable = true` makes the configuration fail to evaluate. …

```
error: …
```

### Why it matters

<!-- Who runs into it: everybody, or only with some setting? What still works? -->

### Reproduce

From the root of a Nixpkgs checkout. `FETCH_HEAD` is this pull request, and `FETCH_HEAD~1` is the `master` below it.

```console
$ git fetch https://github.com/OWNER/nixpkgs BRANCH
```

Without this pull request (long traces are cut at `…`):

```console
$ git checkout FETCH_HEAD~1
$ nix-instantiate ./nixos -A system --arg configuration '{
  boot.isContainer = true;
  system.stateVersion = "26.11";
  services.NAME.enable = true;
}'
…
       error: …
```

With this pull request, the same command:

```console
$ git checkout FETCH_HEAD
$ …
/nix/store/…-nixos-system-nixos-….drv
```

<!-- If the program can run: that it works then, in a NixOS test. Put the test
in <details>, so that it can be copied. -->

Output from `COMMIT` (`master` of DATE), with Nix VERSION on SYSTEM.

### The fix

<!-- What it changes and why so. For a removal: why not a repair. If another
pull request is an alternative, link it, and say that only one can go upstream. -->

### Since when, and is it known?

Since MONTH YEAR, when … (COMMIT).

I searched the open issues and pull requests of NixOS/nixpkgs and found none about this.

## Things done

- [ ] Fits [CONTRIBUTING.md], [pkgs/README.md], [maintainers/README.md] and other READMEs.
- [ ] Follows the [automation/AI policy]. (Not yet, see the end.)
- [ ] Placeholders to fill in: `FILE`, … <!-- What each has to say. Remove this if there are none. -->
- Tested, as applicable:
  - [x] …
  - [ ] Not tested: …

[CONTRIBUTING.md]: https://github.com/NixOS/nixpkgs/blob/master/CONTRIBUTING.md
[automation/AI policy]: https://github.com/NixOS/nixpkgs/blob/master/CONTRIBUTING.md#automationai-policy
[pkgs/README.md]: https://github.com/NixOS/nixpkgs/blob/master/pkgs/README.md
[maintainers/README.md]: https://github.com/NixOS/nixpkgs/blob/master/maintainers/README.md

---

How it was found: … It reported, in `FILE`:

```
…
```

This text was written by an LLM (Claude Code). Before this goes to NixOS/nixpkgs, it has to be rewritten in the submitter's own words: see the automation/AI policy in Nixpkgs' `CONTRIBUTING.md`.
