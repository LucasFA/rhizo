# Questions about rhizo

### Do I need Nix?

No, but it is the easiest way to get rhizo: see [Try it](README.md#try-it).
If you do have Nix, it needs to have flakes turned on, however you got rhizo.

Without Nix, you need Linux, Rust, a C compiler and
[bubblewrap](https://github.com/containers/bubblewrap):

```sh
cargo install --git https://github.com/LucasFA/rhizo rhizo
```

Packages that rhizo can download work with this. Some that it has to build may
not, since the version from Nix also brings a shell for builds.

### Can I use it next to Nix?

Yes. rhizo has its own store and doesn't write to `/nix/store` itself. What its
evaluator can't do yet it leaves to `nix`, if that is there, and `nix` may write
to its store as usual.

### Do I have to change my flake?

No. rhizo reads `flake.nix` and `flake.lock` as they are.

### Will it compile everything?

No. It downloads from the same binary cache as Nix, cache.nixos.org, and checks
the signatures. It only builds what the cache doesn't have.

### Does it work with NixOS and Home Manager?

It can evaluate a NixOS system and check its configuration for mistakes, but not
switch to it. `rhizo check` doesn't know the options of Home Manager yet.

### How do I remove everything?

rhizo keeps things in two directories. Files in a store are read-only, so make
them writable first:

```sh
chmod -R u+w ~/.cache/rhizo ~/.local/share/rhizo
rm -rf ~/.cache/rhizo ~/.local/share/rhizo
```

This also removes the programs that you installed with rhizo. To only free some
space, use `rhizo clean`.

### Does it send my code to an AI?

No. rhizo has no AI in it: `rhizo check` works by fixed rules. It is only made so
that agents can use it well.

### Was it written by AI?

Yes, fully. Where rhizo has to do the same as Nix, tests compare it with the real
Nix.

### Where does the name come from?

From *rhizome*: a stem that grows sideways underground.
