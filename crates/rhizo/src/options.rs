//! The options of NixOS, for `rhizo check`.

use std::sync::{Arc, LazyLock};

use crate::check::Kept;
use rhizo_build::BuildError;
use rhizo_build::index::Ask;
use rhizo_build::installable::Pinned;
use rhizo_core::json::Json;
use rhizo_nix::{LazyOptions, OptionType, Options};

/// All options as a tree: `s` is a set of them, `t` the type of one, and `a`
/// says that readers get something else than what was defined.
const OPTIONS: &str = r#"pkgs: let
  inherit (pkgs) lib;
  inherit (builtins) tryEval seq deepSeq isAttrs mapAttrs;
  eval = import (pkgs.path + "/nixos/lib/eval-config.nix") { system = "x86_64-linux"; modules = [ unchecked ] ++ map module more; };
  # A module that sets an option that doesn't exist would be the only error.
  unchecked = { _module.check = false; };
  module = name: pkgs.path + "/nixos/modules/${name}.nix";
  # Not part of every NixOS, but of tests and images.
  more = [ "virtualisation/qemu-vm" "testing/test-instrumentation" "image/repart" ];
  try = default: x: let r = tryEval x; in if r.success then r.value else default;
  simple = {
    str = "str"; nonEmptyStr = "str"; singleLineStr = "str"; separatedString = "str"; string = "str"; envVar = "str";
    bool = "bool"; boolByOr = "bool"; int = "int"; intBetween = "int"; positiveInt = "int"; float = "float";
    path = "path"; externalPath = "path"; pathInStore = "path"; pathWith = "path"; package = "drv"; shellPackage = "drv";
  };
  # `n` bounds the depth, since submodules may contain themselves.
  type = n: t:
    let
      name = t.name or "";
      nested = t.nestedTypes or { };
      go = type (n - 1);
      known = simple.${name} or null;
      prefixed = p: builtins.substring 0 (builtins.stringLength p) name == p;
    in
    if n == 0 then "any"
    else if known != null then known
    else if name == "passwdEntry path" then "path"
    else if prefixed "strMatching" || prefixed "passwdEntry" then "str"
    else if prefixed "unsignedInt" || prefixed "signedInt" then "int"
    else if name == "nullOr" then [ "or" "null" (go nested.elemType) ]
    else if name == "either" then [ "or" (go nested.left) (go nested.right) ]
    else if name == "listOf" then [ "list" (go nested.elemType) ]
    else if name == "attrsOf" || name == "lazyAttrsOf" || name == "attrsWith" then [ "attrs" (go nested.elemType) ]
    else if name == "unique" || name == "uniq" then go (nested.elemType or null)
    else if name == "coercedTo" then [ "coerced" (go nested.coercedType) (go nested.finalType) ]
    else if name == "enum" then [ "enum" (t.functor.payload.values or t.functor.payload) ]
    else if name == "submodule" then
      let options = removeAttrs (t.getSubOptions [ ]) [ "_module" "_freeformOptions" ]; in
      # A NixOS in NixOS, such as `specialisation.<name>.configuration`.
      if options ? environment && options ? systemd then "nixos"
      # That is also the type of old names of options.
      else if options == { } then "any"
      else [ "sub" (tree (n - 1) options) (nested.freeformType or null != null) ]
    else if name == "attrs" then "set"
    else "any";
  tree = n: s:
    if lib.isOption s then
      { t = try "any" (let r = type n (s.type or { }); in deepSeq r r); }
      // (if s ? apply then { a = 1; } else { })
    else if isAttrs s then { s = mapAttrs (_: v: try { t = "any"; } (let r = tree n v; in seq r r)) s; }
    else { t = "any"; };
in tree 8 (removeAttrs eval.options [ "_module" ])"#;

/// Changes when [`OPTIONS`] does.
pub const FORMAT: u32 = 2;

fn options(v: &Json) -> Options {
    if let Some(Json::Object(set)) = v.get("s") {
        return Options::Set(set.iter().map(|(n, v)| (n.clone(), options(v))).collect());
    }
    Options::Option { ty: option_type(v.get("t").unwrap_or(&Json::Null)), applied: v.get("a").is_some() }
}

fn option_type(v: &Json) -> OptionType {
    let simple = |s: &str| OptionType::Simple(s.to_owned());
    let list = match v {
        Json::String(s) => return simple(s),
        Json::Array(list) => &list[..],
        _ => return simple("any"),
    };
    let boxed = |v| Box::new(option_type(v));
    match list.split_first().map(|(kind, rest)| (kind.as_str().unwrap_or_default(), rest)) {
        Some(("or", types)) => OptionType::Either(types.iter().map(option_type).collect()),
        Some(("list", [t])) => OptionType::List(boxed(t)),
        Some(("attrs", [t])) => OptionType::Attrs(boxed(t)),
        Some(("coerced", [from, to])) => OptionType::Coerced(Box::new([option_type(from), option_type(to)])),
        Some(("enum", [Json::Array(values)])) => {
            let texts: Option<_> = values.iter().map(|v| v.as_str().map(str::to_owned)).collect();
            texts.map_or(simple("any"), OptionType::Enum)
        }
        Some(("sub", [inner, free])) => {
            OptionType::Submodule(Box::new(options(inner)), *free != Json::Bool(false))
        }
        _ => simple("any"),
    }
}

/// The options in a nixpkgs, evaluated when a file needs them and kept in `kept`.
pub fn lazy(flake: Pinned, kept: Kept, system: String, flake_ref: String) -> LazyOptions {
    Arc::new(LazyLock::new(Box::new(move || {
        let find = || -> Result<Json, BuildError> {
            crate::check::cached(&kept, || {
                eprintln!("rhizo: listing the NixOS options of {flake_ref} (once for each version)");
                crate::index::ask(&flake, &system, Ask::Apply(OPTIONS))
            })
        };
        match find() {
            Ok(v) => Some(options(&v)),
            Err(e) => {
                eprintln!("rhizo: options of NixOS are not checked: {e}");
                None
            }
        }
    })))
}
