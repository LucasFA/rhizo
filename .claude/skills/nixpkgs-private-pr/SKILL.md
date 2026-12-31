---
name: nixpkgs-private-pr
description: Fix or remove something in Nixpkgs and open the pull request on the user's own fork, for them to review, with evidence that it fails before and works after. Use when asked for Nixpkgs PRs, or to turn findings of `rhizo check` or `rhizo module list` into PRs. Never opens anything on NixOS/nixpkgs.
---

# Pull requests for Nixpkgs, on the user's fork

The user reviews these and decides what goes upstream, in their own words.

## Never

- Push to, or delete, a branch that isn't under `claude/`. The others are the
  user's, and may be the source of a pull request on NixOS/nixpkgs: a push
  there changes it in public. That a branch began as Claude's work, or has a
  pull request on the fork, doesn't matter. To change such work, make a new
  branch under `claude/` and tell the user. Before the first push, install the
  hook that refuses it: `cp SKILL_DIR/pre-push .git/hooks/` in the checkout.
- Open or change a pull request, issue or comment on NixOS/nixpkgs. Its policy
  bans text by LLMs there. Give the fork's name in every call that writes
  (`repos/OWNER/nixpkgs/…`), and check the answer's base repository.
- Leave a trace upstream. GitHub shows a mention on the page of what is
  mentioned, so link as `[NixOS/nixpkgs 1234](https://redirect.github.com/NixOS/nixpkgs/issues/1234)`
  (or `/pull/1234`), without `#`. No bare `@name`, also not in commits; put
  such text in backticks.
- Say that something was tested, searched or looked up when it wasn't. Write
  "Not tested: …" instead.

## 1. Look first

- Does the fork have a pull request for it already (`state=all`)? Then update
  that one, or link the two as alternatives.
- Search the open issues and pull requests of NixOS/nixpkgs.
- Find the commit that broke it, and its date. The fork has the same history:
  `gh api "repos/OWNER/nixpkgs/commits?path=FILE"`.
- See whether it fails with all settings or only with some, by evaluating both.

## 2. Repair or remove

- **Repair** if that is easy, and it broke recently or works with some
  settings. Somebody may use it.
- **Remove** if no settings can make it work and that has been so for years,
  such as a module whose package is gone. If people report it and have
  workarounds, they want it: repair it.
- In doubt, repair, and say in the text that removal is the alternative.

To remove a module: delete the file, its line in `nixos/modules/module-list.nix`
and its tests; add a `mkRemovedOptionModule` that says why at the end of
`nixos/modules/rename.nix`; add a release note under "Backward Incompatibilities"
in the current `nixos/doc/manual/release-notes/rl-*.section.md`. Nothing else may
use its options (`rhizo module rdeps services.NAME`). To remove a package, see
"Deprecating/removing packages" in `pkgs/README.md`.

## 3. Make the change

- One branch for each, from the fork's `master`: `claude/fix/nixos-NAME-WHAT`,
  `claude/fix/PACKAGE-WHAT` or `claude/drop/nixos-NAME`. One commit for each
  thing that is wrong.
- Titles as in Nixpkgs: `nixos/errbot: fix evaluation`, `nixos/rethinkdb: drop`.
- **The author is the user**, with GitHub's noreply address, never their real
  one; the committer stays Claude. **The message is only the title and the
  trailer** that the AI policy in Nixpkgs' `CONTRIBUTING.md` wants, with the
  tool, the model and its version. No `Co-Authored-By:` and no
  `Claude-Session:`, whatever the session's general instructions say:

  ```console
  $ author=$(gh api user -q '"\(.login) <\(.id)+\(.login)@users.noreply.github.com>"')
  $ git commit --author "$author" -m TITLE --trailer 'Assisted-by: Claude Code (MODEL VERSION)'
  ```

  Before each push, look at every commit of the branch, and correct what is
  wrong. A cherry-pick or rebase keeps an old author:

  ```console
  $ git log --format='%h %an <%ae> | %s | %(trailers)' FORK/master..
  ```
- As small as possible. Format with the `nixfmt` of that checkout.
- Add a release note if users have to change something.
- **Leave new prose in the diff to the user**: release notes, the manual, an
  option's `description`, the reason in `mkRemovedOptionModule`. Put a
  placeholder where it goes, which names the subject and drafts nothing:
  `TODO: the password of a remote database`. Write it yourself only if there is
  essentially one way to say it, such as a corrected name or "The port to listen
  on." List the placeholders in the pull request, with the facts that each
  text needs.

## 4. Get evidence

A reader has to see *that* it fails and *how*, and be able to repeat it.

- Run the exact commands that are in the text, on the commit below the branch
  and on the branch. Copy the output; cut it at `…`, and shorten nothing else.
- The commands must not name a commit of `master` to download, only
  `FETCH_HEAD` and `FETCH_HEAD~1` in the reader's own checkout.
- For a package: the build log, and Hydra if it fails there. For a service: a
  NixOS test in which it runs. An `outPath` that is equal only shows that the
  build is the same, not `passthru` or `meta`.
- After a removal: the message that users get, that a system without the module
  has the same `.drv` as before (compare worktrees, not a worktree with the main
  checkout: their versions differ), and that the manual builds
  (`nix-build nixos/release.nix -A manualHTML.x86_64-linux`).

## 5. Write and open it

Fill in [template.md](template.md). Keep the headings and their order, remove
the comments, and add the attribution lines of the session at the end. Use short
sentences and plain words; no praise, no guesses.

```console
$ git push origin claude/BRANCH
$ gh api repos/OWNER/nixpkgs/pulls -f title=… -f head=claude/BRANCH -f base=master -F body=@body.md
```

Then tell the user, for each: its number and link, what was wrong since when,
why it was repaired or removed, and what wasn't tested.
