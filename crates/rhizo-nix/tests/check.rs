//! What the type checker finds, and what it must accept.

use rhizo_nix::{Names, Prelude, Shape, check, parse};

fn set(names: &[(&str, &str)]) -> Shape {
    let shape = |k: &str| match k {
        "drv" => Shape::Package(vec!["^dev".into(), "tests".into()]),
        k => Shape::Kind(k.to_owned()),
    };
    Shape::Set(names.iter().map(|(n, k)| ((*n).to_owned(), shape(k))).collect())
}

/// A small nixpkgs.
fn prelude() -> Prelude {
    let drvs = ["hello", "ripgrep", "zlib", "openssl"].map(|n| (n, "drv"));
    let functions = ["fetchurl", "fetchFromGitHub", "runCommand", "writeText", "callPackage"];
    let pkgs: Vec<_> = drvs.into_iter().chain(functions.map(|n| (n, "lambda"))).collect();
    let mut lib =
        match set(&["optional", "optionals", "optionalString", "concatStringsSep", "genAttrs"]
            .map(|n| (n, "lambda")))
        {
            Shape::Set(lib) => lib,
            _ => unreachable!(),
        };
    lib.insert("licenses".into(), set(&[("mit", "any"), ("gpl3Plus", "any")]));
    lib.insert("maintainers".into(), set(&[("eelco", "any")]));
    let stdenv =
        set(&[("mkDerivation", "lambda"), ("cc", "drv"), ("isLinux", "bool"), ("hostPlatform", "any")]);
    let common = vec!["buildInputs".to_owned()];
    Prelude::new(Some(&Names { pkgs: set(&pkgs), lib: Shape::Set(lib), stdenv, common }))
}

/// The errors in a file, as `code: marked text: message`.
fn errors(src: &str, ty: Option<&str>) -> Vec<String> {
    let file = parse(src).unwrap_or_else(|e| panic!("{}: {src}", e.message));
    let found = check(&file, src, &prelude(), ty).unwrap();
    found
        .iter()
        .map(|d| format!("{}: {}: {}", d.code, &src[d.start as usize..d.end as usize], d.message))
        .collect()
}

#[track_caller]
fn good(src: &str) {
    assert_eq!(errors(src, None), [""; 0], "{src}");
}

/// Exactly one error, which contains each of `parts`.
#[track_caller]
fn bad(src: &str, parts: &[&str]) {
    one(src, None, parts);
}

#[track_caller]
fn one(src: &str, ty: Option<&str>, parts: &[&str]) {
    let found = errors(src, ty);
    let ok = found.len() == 1 && parts.iter().all(|p| found[0].contains(p));
    assert!(ok, "{src}\nexpected {parts:?}, found {found:#?}");
}

/// A file that uses types for most things.
const TOOL: &str = r#"
#: type System = "x86_64-linux" | "aarch64-linux"
#: { pkgs : Nixpkgs, system : System } -> Drv
{ pkgs, system }:
let
  #: { name : String, script : String, doCheck? : Bool, deps? : [Drv] } -> Drv
  mkTool = { name, script, doCheck ? true, deps ? [ ] }:
    pkgs.runCommand name { nativeBuildInputs = deps; } script;
  #: System -> String
  arch = s: if s == "x86_64-linux" then "x86" else "arm";
in
mkTool {
  name = "greeting-${arch system}";
  script = "${pkgs.hello}/bin/hello > $out";
  deps = [ pkgs.ripgrep ];
}
"#;

#[test]
fn a_typed_file() {
    good(TOOL);
    good(
        &TOOL
            .replace("pkgs.hello}", "pkgs.hello.dev}${pkgs.hello.version}${toString pkgs.hello.buildInputs}"),
    );
    for (from, to, parts) in [
        ("deps = [ p", "dpes = [ p", ["type.unexpected: dpes", "did you mean 'deps'?"]),
        (
            "script = \"${pkgs.hello}/bin/hello > $out\"",
            "script = 1",
            ["type.mismatch: 1", "expected String, found Int"],
        ),
        (
            "arch system",
            "arch \"x86-linux\"",
            ["type.mismatch: \"x86-linux\"", "\"aarch64-linux\", found \"x86-linux\""],
        ),
        ("pkgs.ripgrep", "pkgs.ripgerp", ["type.no-attribute: ripgerp", "did you mean 'ripgrep'?"]),
        ("pkgs.hello", "pkgs.helo", ["type.no-attribute: helo", "did you mean 'hello'?"]),
        (
            "pkgs.hello}",
            "pkgs.hello.dve}",
            ["type.no-attribute: dve", "the package hello has no attribute 'dve'; did you mean 'dev'?"],
        ),
        ("arch system", "arch sytsem", ["type.undefined: sytsem", "did you mean 'system'?"]),
        (
            "  name = \"greeting-${arch system}\";",
            "",
            ["type.missing", "attribute 'name' : String is missing"],
        ),
    ] {
        assert!(TOOL.contains(from), "{from}");
        bad(&TOOL.replacen(from, to, 1), &parts);
    }
}

/// A package as in nixpkgs, without any types in it.
const PACKAGE: &str = r#"
{ lib, stdenv, fetchFromGitHub, zlib, openssl ? null, withSsl ? stdenv.hostPlatform.isLinux }:
stdenv.mkDerivation (finalAttrs: {
  pname = "tool";
  version = "1.0";
  src = fetchFromGitHub {
    owner = "tool";
    repo = finalAttrs.pname;
    tag = "v${finalAttrs.version}";
    hash = lib.fakeHash or "";
  };
  buildInputs = [ zlib ] ++ lib.optionals withSsl [ openssl ];
  configureFlags = [ "--prefix=${placeholder "out"}" ];
  passthru.tests.run = finalAttrs.finalPackage.overrideAttrs { doCheck = true; };
  meta = {
    description = "Tool ${finalAttrs.version}";
    license = with lib.licenses; [ mit gpl3Plus ];
    maintainers = [ lib.maintainers.eelco ];
  };
})
"#;

#[test]
fn an_untyped_package() {
    assert_eq!(errors(PACKAGE, Some("Package")), [""; 0]);
    for (from, to, parts) in [
        (
            "stdenv, fetchF",
            "stdenvv ? 1, stdenv, fecthFromGitHub, fetchF",
            ["type.no-package: fecthFromGitHub", "nixpkgs has no"],
        ),
        ("owner =", "onwer =", ["type.misspelt: onwer", "looks like a misspelt 'owner'"]),
        ("finalAttrs.pname", "finalAttrs.pnmae", ["type.no-attribute: pnmae", "did you mean 'pname'?"]),
        ("[ zlib ] ++", "zlib ++", ["type.mismatch: zlib", "expected [DrvInput], found the package zlib"]),
        ("version = \"1.0\"", "version = 1", ["type.mismatch: 1", "expected String | Null, found Int"]),
        ("gpl3Plus", "gpl3plus", ["type.undefined: gpl3plus", "did you mean 'gpl3Plus'?"]),
        ("maintainers.eelco", "maintainers.elco", ["type.no-attribute: elco", "did you mean 'eelco'?"]),
    ] {
        assert!(PACKAGE.contains(from), "{from}");
        let found = errors(&PACKAGE.replacen(from, to, 1), Some("Package"));
        assert!(
            found.iter().any(|e| parts.iter().all(|p| e.contains(p))),
            "{to}: {parts:?}, found {found:#?}"
        );
    }
}

#[test]
fn conditions_narrow_types() {
    let with =
        |body: &str| format!("#: {{ a : String | Null, r : {{ x? : Int }} }} -> Any\n{{ a, r }}: {body}");
    for body in [
        "if a != null then \"${a}\" else \"\"",
        "if a == null then \"\" else \"${a}\"",
        "if null == a || a == \"\" then \"\" else \"${a}\"",
        "a != null && \"${a}\" == \"\"",
        "a == null || \"${a}\" == \"\"",
        "assert a != null; \"${a}\"",
        "if !(a != null) then \"\" else \"${a}\"",
        "if builtins.isString a then \"${a}\" else \"\"",
        "if r ? x then r.x + 1 else 0",
        "(r.x or 1) + 1",
        "if builtins.hasAttr \"x\" r then r.x + 1 else 0",
        "if builtins.hasAttr \"y\" r then r.y else 0",
        "if r ? y then r.y else 0",
    ] {
        good(&with(body));
    }
    bad(&with("\"${a}\""), &["type.not-a-string: a", "it may be null"]);
    bad(&with("if a == null then \"${a}\" else \"\""), &["type.not-a-string: a", "Null can't"]);
    bad(&with("r.x"), &["type.may-be-missing: x", "use `or`"]);
    bad(&with("if r ? y then r.x else 0"), &["type.may-be-missing: x"]);
}

#[test]
fn generic_functions() {
    good("#: [Int]\nbuiltins.map (x: x + 1) [ 1 2 ]");
    bad("#: [String]\nbuiltins.map (x: x + 1) [ 1 2 ]", &["type.mismatch", "expected String, found Int"]);
    bad("builtins.map (x: x.b) [ { a = 1; } ]", &["type.no-attribute: b", "this set has no attribute 'b'"]);
    good("(builtins.listToAttrs [ { name = \"a\"; value = { n = 1; }; } ]).a.n + 1");
    bad("(builtins.mapAttrs (n: v: { inherit v; }) { a = 1; }).a.w", &["type.no-attribute: w"]);
    good("let\n#: a -> [a]\nf = x: [ x ]; in builtins.head (f 1) + 1");
    bad("let\n#: a -> [a]\nf = x: [ 1 ]; in f", &["type.mismatch: 1", "expected a, found Int"]);
}

#[test]
fn functions_and_sets() {
    bad("({ a, b ? 1 }: a) { a = 1; c = 2; }", &["type.unexpected: c", "attribute 'c' is not expected"]);
    good("({ a, b ? 1, ... }: a) { a = 1; c = 2; }");
    bad("1 2", &["type.not-a-function: 1", "Int, not a function"]);
    good("{ __functor = self: x: x; } 1");
    bad("{ a = 1; }.b", &["type.no-attribute: b"]);
    good("({ a = 1; } // { b = 2; }).b + 1");
    bad("rec { a = b.c; b = { d = 1; }; }", &["type.no-attribute: c"]);
    good("let a = { x = b; }; b = { y = a; }; in a.x.y.x");
    bad("\"a\" + { }", &["type.not-a-string: { }"]);
    bad("\"${1}\"", &["type.not-a-string: 1", "use `toString`"]);
    good("{ ${if true then \"a\" else null} = 1; }");
    // Nothing needs it, so Nix wouldn't notice.
    bad("let unused = zz; in 1", &["type.undefined: zz"]);
}

#[test]
fn what_types_say_about_themselves() {
    bad("#: Strin\n1", &["type.unknown-type: Strin", "did you mean 'String'?"]);
    bad("#: [String\n1", &["type.syntax"]);
    bad("#: Int Int\n1", &["type.syntax"]);
    bad("[ 1\n#: Int\n]", &["type.loose"]);
    bad("#: type A = Int\n#: type A = String\n#: A\n1", &["type.duplicate"]);
    let both = "#: type A = { a : Int, b? : Int }\n#: A & { b : String }\n";
    good(&format!("{both}{{ a = 1; b = \"\"; }}"));
    bad(&format!("{both}{{ a = 1; }}"), &["type.missing", "'b' : String"]);
    bad("#: { a : Int } & Int\n1", &["type.syntax", "Int is not one"]);
    bad("#: type A = A & { }\n#: A\n1", &["type.syntax", "A & { } is not one"]);
    // Types that contain themselves.
    let tree = "#: type Tree = { value : Int, children : [Tree] }\n#: Tree\n";
    good(&format!("{tree}{{ value = 1; children = [ {{ value = 2; children = [ ]; }} ]; }}"));
    let wrong = format!("{tree}{{ value = 1; children = [ {{ value = \"2\"; children = [ ]; }} ]; }}");
    bad(&wrong, &["type.mismatch: \"2\"", "expected Int"]);
}

#[test]
fn with_in_typed_files() {
    good("#: { lib : Lib } -> Any\n{ lib }: with lib; with lib.licenses; [ mit optional ]");
    bad("#: { a : Int }\nlet s = { a = 1; }; in with s; { inherit a; }", &["type.with: s"]);
    good("let s = { a = 1; }; in with s; a");
}

#[test]
fn an_unknown_type_to_check_against() {
    let file = parse("1").unwrap();
    assert!(check(&file, "1", &prelude(), Some("Packge")).unwrap_err().contains("there is no type Packge"));
}
