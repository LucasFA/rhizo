# Type notation in the Nix world

What is written about the types in the comments of nixpkgs, such as
`singleton :: a -> [a]`, and how `#:` comments differ. Looked up on 2027-01-02;
counts are for the `lib` of nixpkgs 335dc54.

**No official definition exists.** The notation is a habit that comes from
Haskell. Nothing in Nix reads it, and we know of nothing in nixpkgs that checks
it.

## What is written down

| Source | What it settles |
|--------|-----------------|
| [RFC 145](https://github.com/NixOS/rfcs/blob/master/rfcs/0145-doc-strings.md) (accepted) | A documentation comment is `/** … */` and contains CommonMark. Types only appear in its examples, and it says it is good that such features "remain unspecified" |
| [nixdoc](https://github.com/nix-community/nixdoc) | Its examples have the signature in a code block under a `# Type` heading. In older comments it is a line with `Type:`, which the README calls a "faux-type signature" |
| [nixpkgs e394a579](https://github.com/NixOS/nixpkgs/commit/e394a579b01a994d7c487e49dd2aaa7d97ebf16e) (March 2026) | The closest to a convention for nixpkgs: the rules that one commit applied to `lib`. They are only in its message, see below |
| [nix-types](https://typednix.dev/specification/grammar.html) | A draft of a specification, with tokens and operators. Its syntax section is "under construction", and `lib` doesn't follow it in places |
| [tix](https://jrmurr.github.io/tix/annotations.html) | The syntax of one type checker, which reads `# Type` sections. It goes further than the others: `~T`, `Partial(T)`, `a -> a is T` |
| [Typing Nix](https://www.tweag.io/blog/2017-05-23-typing-nix/) (2017) | Ideas for a type system for Nix, not for these comments |

The rules in e394a579:

- Types start with a capital (`Int`, `Derivation`), type variables with a small
  letter (`a`).
- `[x]` is a list with elements of one type. `List` is for mixed ones.
- `AttrSet` is any set. `{ a :: T; b :: U; }` has known attributes, `...` at the
  end allows others, and `{ [String] :: x }` has values of one type.
- `{ a = value; }` is for an attribute whose value is known.
- `Any`, not `a`, if the variable would be used only once.

## Where they disagree

| | nixpkgs `lib` | nix-types | tix | rhizo, in `#:` |
|---|---|---|---|---|
| Has the type | `f :: T` | `f :: T` | `f :: T` | `T` above `f`; `f : T` in `nixpkgs.types` |
| Set | `{ a :: T; }` | `{ a :: T; }` | `{ a: T, }` | `{ a : T }` |
| Values of one type | `{ [String] :: T }` | `{ [ n :: String ] :: T }` or `{ ${n} :: T }` | `{ _: T }` | `{ ... : T }` |
| Optional attribute | `a? :: T` | `a :: T ?` | not in its list | `a? : T` |
| Any set | `AttrSet` | `{ ... }` | `{ ... }` | `{ ... }` |
| Anything | `Any` | use a variable | not in its list | `Any` (not checked) |
| Derivation | `Derivation` | `Derivation` | not in its list | `Drv` |
| Names of types | `String` | `String` | `string` or `String` | `String` |

`[T]`, `T -> U` and `T | U` are the same everywhere.

## How consistent `lib` is

Of 383 `# Type` sections, 381 contain a `::`. Most follow the rules above. What
a parser has to expect besides:

- **Other separators:** three use `,` between attributes instead of `;`
  (`toSource`), and three have `:` instead of `::` after the name (`isFunction`).
- **Two ways to write a set:** 51 say `AttrSet` and 32 `{ [String] :: … }`.
- **Optional attributes:** `newScope? :: T`, but also `Bool ? false`
  (`gitTrackedWith`).
- **Prose and sketches:** `sortOn` ends in "for comparable b", `pipe` has
  `[(a -> b) (b -> c) ... (y -> z)]`, and `toExtension` has three types with "or"
  between them.
- **Names that nothing defines:** `SourceLike`, `ComparableVal`, `StorePath`.

Some are also not what Nix does. `getExe` is documented to give a `StorePath`,
and gives a string. Others are narrower than what works: `optionalString` also
takes a path.

## What this means for rhizo

- **Signatures are copied, not read.** `rhizo check` ignores `# Type` sections.
  The types it uses for `lib` are in `crates/rhizo-nix/src/nixpkgs.types`, and
  149 of them come from these sections, in our notation and widened where Nix
  takes more.
- **They are tested first.** An error has to be surely wrong (OBJECTIVES.md, D2),
  and a wrong comment would become a false error. So the test
  `functions_refuse_what_their_types_do` in `crates/rhizo-eval/tests/parity.rs`
  calls the functions with arguments that their types don't allow, and expects
  them to fail.
- **If rhizo ever reads them directly,** e394a579 is the grammar to start from.
  It should skip what it can't parse, and only give hints for the rest.

The syntax of `#:` is in the [reference](reference.md#checking-nix-files), and its
grammar at the top of `crates/rhizo-nix/src/types.rs`.
