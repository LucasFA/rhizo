//! What the type checker finds, and what it must accept.

use rhizo_nix::{Names, OptionType, Options, Prelude, Session, Shape, parse};
use std::sync::{Arc, LazyLock};

fn set(names: &[(&str, &str)]) -> Shape {
    let shape = |k: &str| match k {
        "drv" => Shape::Package(vec!["^dev".into(), "tests".into()]),
        "names" => Shape::Names("numpy\nrequests\nbuildPythonPackage\npython".into()),
        k => Shape::Kind(k.to_owned()),
    };
    Shape::Set(names.iter().map(|(n, k)| ((*n).to_owned(), shape(k))).collect())
}

/// A small nixpkgs.
fn names() -> Names {
    let drvs = ["hello", "ripgrep", "zlib", "openssl", "python3"].map(|n| (n, "drv"));
    let functions = [
        "fetchurl",
        "fetchFromGitHub",
        "runCommand",
        "writeText",
        "callPackage",
        "makeDesktopItem",
        "buildNimPackage",
    ];
    let pkgs: Vec<_> = drvs
        .into_iter()
        .chain(functions.map(|n| (n, "lambda")))
        .chain([("python3Packages", "names"), ("php", "drv"), ("php_8_4", "drv"), ("phpstan", "drv")])
        .collect();
    let mut lib = match set(&[
        "optional",
        "optionals",
        "optionalString",
        "concatStringsSep",
        "genAttrs",
        "mkIf",
        "mkMerge",
        "mkForce",
        "mkDefault",
        "mkEnableOption",
        "mkPackageOption",
        "max",
        "const",
        "genList",
        "concatStrings",
        "foldl'",
        "foldr",
        "converge",
    ]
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
    let python = "numpy\nhomeassistant\nbuildPythonPackage".into();
    let nested = [("home-assistant.python3Packages".to_owned(), Shape::Names(python))].into();
    Names { pkgs: set(&pkgs), nested, lib: Shape::Set(lib), stdenv, common, options: None }
}

fn prelude() -> Prelude {
    Prelude::new(Some(&names()))
}

/// The errors and hints for a file, as `code: marked text: message`, and with
/// `hint ` before a hint.
fn errors(src: &str, ty: Option<&str>) -> Vec<String> {
    let file = parse(src).unwrap_or_else(|e| panic!("{}: {src}", e.message));
    let found = Session::new(prelude()).check(&file, src, None, ty).unwrap();
    found
        .iter()
        .map(|d| {
            let (hint, marked) = (if d.hint { "hint " } else { "" }, &src[d.start as usize..d.end as usize]);
            format!("{hint}{}: {marked}: {}", d.code, d.message)
        })
        .collect()
}

/// An error is surely wrong. What Nix may accept is a hint.
#[test]
fn errors_and_hints() {
    let package =
        |args: &str| format!("{{ lib, stdenv, hello, runCommand }}: stdenv.mkDerivation {{ {args} }}");
    for (hint, args, part) in [
        (true, "dontStrip = 1;", "expected Bool, found Int"),
        (true, "postFixup = lib.optional true \"a\";", "found [\"a\"]"),
        (true, "hardeningDisable = \"all\";", "expected [String]"),
        (true, "cmakeFlag = [ ];", "misspelt 'cmakeFlags'"),
        (true, "buildInputs = [ (lib.optionals true hello) ];", "found the package hello"),
        // `stdenv` goes through this list, and Nix can't make a string of a function.
        (false, "buildInputs = hello;", "found the package hello"),
        (false, "postFixup = x: x;", "expected String"),
        // What is inside is for another function.
        (false, "postFixup = lib.concatStringsSep 1 [ ];", "expected String, found Int"),
        (false, "postFixup = \"${1}\";", "can't be put in a string"),
        (false, "buildInputs = [ nothing ];", "undefined variable"),
    ] {
        let found = errors(&package(args), Some("Package"));
        let ok = found.len() == 1 && found[0].starts_with("hint ") == hint && found[0].contains(part);
        assert!(ok, "{args}: {found:#?}");
    }
    one("{ runCommand }: runCommand \"a\" { } 1", Some("Package"), &["hint type.mismatch", "found Int"]);
    one("{ runCommand }: runCommand 1 { } \"a\"", Some("Package"), &["type.mismatch: 1:"]);
}

/// What a fold makes may look different after each step.
#[test]
fn folds() {
    for right in [
        "(lib.foldl' (acc: x: { v = acc; }) { } [ 1 2 ]).v.v",
        "(lib.foldr (x: acc: [ acc ]) 1 [ 1 ]) ++ [ 2 ]",
        "(lib.converge (x: if x ? a then x else { a = 1; }) { }).a",
    ] {
        let found = errors(&format!("{{ lib }}: {right}"), Some("Package"));
        assert_eq!(found, [""; 0], "{right}");
    }
    one("{ lib }: lib.foldl' (acc: x: acc) 1 2", Some("Package"), &["expected [", "found Int"]);
}

#[test]
fn sums() {
    let line = "{ lib }: lib.concatStrings (lib.genList (lib.const \"=\") (lib.max 1 2 + 5))";
    assert_eq!(errors(line, Some("Package")), [""; 0]);
    good("x: builtins.genList (i: i) (1 + x)");
    good("builtins.head [ 1 \"a\" ] + 1");
    bad("builtins.head [ 1 \"a\" ] + null", &["type.not-a-string"]);
    one("{ lib }: \"a\" + lib.max 1 2", Some("Package"), &["type.not-a-string", "Int | Float"]);
    // This took twice as long with each part.
    good(&format!("x: \"a\"{}", " + \"${x}\"".repeat(200)));
}

/// The package that `mkPackageOption` names.
#[test]
fn package_options() {
    let option = |args: &str| format!("{{ lib, pkgs, ... }}: {{ a = lib.mkPackageOption {args}; }}");
    for right in [
        r#"pkgs "hello" { }"#,
        r#"pkgs "Hi" { default = "hello"; }"#,
        r#"pkgs "Hi" { default = [ "python3Packages" "numpy" ]; }"#,
        r#"pkgs [ "python3Packages" "numpy" ] { nullable = true; }"#,
        r#"pkgs "Hi" { default = null; }"#,
        r#"pkgs.python3Packages "numpy" { }"#,
        // Nobody knows these.
        r#"pkgs "Hi" { default = lib.nothing or "a"; }"#,
        r#"pkgs "h${"i"}" { }"#,
        r#"pkgs "Hi" (import ./x.nix)"#,
        // Another default takes its place, or may do so.
        r#"pkgs "Hi" { } // { default = 1; }"#,
        r#"pkgs "Hi" { } // import ./x.nix"#,
    ] {
        let found = errors(&option(right), Some("{ pkgs : Nixpkgs, lib : Lib, ... } -> Any"));
        assert!(found.iter().all(|e| !e.contains("Nixpkgs has")), "{right}: {found:#?}");
    }
    for (wrong, name) in [
        (r#"pkgs "helo" { }"#, "helo"),
        (r#"pkgs "hello" { default = "helo"; }"#, "helo"),
        (r#"pkgs "helo" { } // { description = "a"; }"#, "helo"),
        (r#"pkgs "python3Packages.numpy" { }"#, "python3Packages.numpy"),
        (r#"pkgs [ "python3Packages" "nunpy" ] { }"#, "nunpy"),
    ] {
        let src = option(wrong);
        let file = parse(&src).unwrap();
        let ty = Some("{ pkgs : Nixpkgs, lib : Lib, ... } -> Any");
        let found = Session::new(prelude()).check(&file, &src, None, ty).unwrap();
        let one = found.iter().filter(|d| d.message.contains(&format!("no attribute '{name}'")));
        // Another package may be what is meant, or not.
        assert!(one.clone().count() == 1 && one.clone().all(|d| !d.hint && d.fix.is_none()), "{found:#?}");
    }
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

/// What an editor would show at `|`: the type there, and the names that could
/// be there and start with what is before it.
fn probe(src: &str, ty: Option<&str>) -> (String, Vec<String>) {
    let at = src.find('|').unwrap();
    let src = src.replacen('|', "", 1);
    let file = parse(&src).unwrap_or_else(|e| panic!("{}: {src}", e.message));
    let probe = Session::new(prelude()).probe(&file, &src, None, ty, at as u32).unwrap();
    let start = src[..at].rfind(|c: char| !c.is_alphanumeric()).map_or(0, |i| i + 1);
    let names = probe.names.keys().filter(|n| n.starts_with(&src[start..at])).map(|n| n.to_string());
    (probe.found.map(|f| f.1.to_string()).unwrap_or_default(), names.collect())
}

#[test]
fn what_editors_show() {
    let package = |src: &str| probe(src, Some("Package"));
    let (ty, names) = package("{ python3Packages }: python3Packages.num|py");
    assert_eq!((&*ty, &*names), ("Any", &["numpy".to_owned()][..]));
    assert_eq!(package("{ zl| }: zl").1, ["zlib"]);
    assert_eq!(package("{ zlib, hello }: [ zl|ib ]"), ("the package zlib".into(), vec!["zlib".into()]));
    assert_eq!(package("{ zlib }: zlib.ver|sion"), ("String".into(), vec!["version".into()]));
    assert_eq!(package("{ python3 }: python3.withPackages (ps: with ps; [ req| ])").1, ["requests"]);
    assert_eq!(package("{ stdenv }: stdenv.mkDerivation { pname = \"a\"; dontUnp| = 1; }").1, ["dontUnpack"]);
    assert_eq!(
        probe("let ab = 1; ac = \"\"; in a|b", None),
        ("Int".into(), vec!["ab".into(), "abort".into(), "ac".into()])
    );
}

/// What to write instead, where that is clear.
#[test]
fn fixes() {
    let fixes = |src: &str| -> Vec<Option<String>> {
        let file = parse(src).unwrap();
        let found = Session::new(prelude()).check(&file, src, None, Some("Package")).unwrap();
        found.into_iter().map(|d| d.fix).collect()
    };
    let to = |name: &str| vec![Some(name.to_owned())];
    assert_eq!(fixes("{ ripgerp }: 1"), to("ripgrep"));
    assert_eq!(fixes("{ zlib }: zlib.versoin"), to("version"));
    assert_eq!(fixes("{ lib }: lib.optionala true 1"), [None], "optional or optionals");
    assert_eq!(
        fixes("{ stdenv }: stdenv.mkDerivation { pname = \"a\"; dontUnpak = true; }"),
        to("dontUnpack")
    );
    assert_eq!(fixes("{ hlelo }: hello"), [Some("hello".to_owned()), None], "the argument is wrong");
    // More than the name is there.
    assert_eq!(fixes("{ zlib }: zlib.\"versoin\""), [None]);
    assert_eq!(fixes("{ zlib }: nothing"), [None]);
}

/// `buildNimPackage` also takes a function with two arguments.
#[test]
fn final_and_previous() {
    let file = |args: &str| {
        format!(
            "{{ buildNimPackage }}: buildNimPackage ({args} {{ pname = \"a\"; version = \"1\"; name = ??; }})"
        )
    };
    let check = |args: &str, name: &str| errors(&file(args).replace("??", name), Some("Package"));
    for args in ["", "final:", "final: previous:"] {
        assert_eq!(check(args, "\"a\""), [""; 0], "{args}");
        assert!(check(args, "1")[0].contains("expected String, found Int"), "{args}");
    }
    assert_eq!(check("final:", "final.version"), [""; 0]);
    assert!(check("final:", "final.vresion")[0].contains("did you mean 'version'?"));
    assert_eq!(check("final: previous:", "final.version + previous.version"), [""; 0]);
}

/// Files that `callPackage` of a set in nixpkgs is for.
#[test]
fn packages_in_sets() {
    let python = Some("PythonPackage");
    let file = |args: &str| {
        format!("{{ {args}, buildPythonPackage, hello, lib }}: buildPythonPackage {{ {{}} }}")
            .replace("{}", "pname = \"a\"; version = \"1\"; buildInputs = [ hello.dev ];")
    };
    assert_eq!(errors(&file("numpy, pkgs"), python), [""; 0]);
    one(&file("numpi"), python, &["type.no-package: numpi", "did you mean 'numpy'?"]);
    one(&file("numpy").replace("buildInputs", "buildInput"), python, &["type.misspelt"]);
    one(&file("numpy").replace("hello.dev", "hello.dov"), python, &["type.no-attribute"]);
    one(&file("zlib"), Some("Package"), &["type.no-package: buildPythonPackage"]);

    // A set inside of a package. It has the builders of `python3Packages`.
    let nested = Some("HomeAssistantPackage");
    assert_eq!(errors(&file("numpy, homeassistant"), nested), [""; 0]);
    one(&file("numpy, homeassistant"), python, &["type.no-package: homeassistant"]);
    one(&file("numpi"), nested, &["type.no-package: numpi", "did you mean 'numpy'?"]);
    one(&file("numpy").replace("buildInputs", "buildInput"), nested, &["type.misspelt"]);
    // One that this nixpkgs doesn't have.
    assert_eq!(errors(&file("django"), Some("NetboxPackage")), [""; 0]);

    // Of an unknown set, nothing is known that nixpkgs doesn't have, and its
    // `hello` may be another one.
    let scope = Some("ScopePackage");
    let ok = "{ mkFoo, hello, callPackage }: [ (mkFoo { }) hello.foo (callPackage ./foo.nix { }) ]";
    assert_eq!(errors(ok, scope), [""; 0]);
    one("{ lib, mkFoo }: mkFoo lib.optionl", scope, &["type.no-attribute", "optional"]);
}

#[test]
fn desktop_items() {
    let item = |more: &str| {
        format!("{{ makeDesktopItem }}: makeDesktopItem {{ name = \"a\"; desktopName = \"A\"; {more} }}")
    };
    assert_eq!(errors(&item("terminal = false; actions.b.name = \"B\";"), Some("Package")), [""; 0]);
    one(&item("catgories = [ ];"), Some("Package"), &["type.unexpected", "categories"]);
    one(&item("categories = \"Game\";"), Some("Package"), &["type.mismatch", "[String]"]);
}

#[test]
fn sets_of_packages() {
    let file = |body: &str| format!("#: {{ pkgs : Nixpkgs }} -> Any\n{{ pkgs }}: {body}");
    let missing = "pkgs.python3Packages has no attribute 'numpi'; did you mean 'numpy'?";
    good(&file("pkgs.python3Packages.numpy.version"));
    bad(&file("pkgs.python3Packages.numpi"), &["type.no-attribute", missing]);
    bad(&file("pkgs.python3.pkgs.numpi"), &["type.no-attribute", "has no attribute 'numpi'"]);
    good(&file("pkgs.python3.withPackages (ps: [ ps.numpy ps.requests ])"));
    bad(&file("pkgs.python3.withPackages (ps: [ ps.numpi ])"), &["type.no-attribute", "numpi"]);
    let list = "{ python3Packages }: with python3Packages; [ numpy requests ]";
    assert_eq!(errors(list, Some("Package")), [""; 0]);
    let argument = "{ python3 }: python3.withPackages (ps: with ps; [ numpy reqests ])";
    one(argument, Some("Package"), &["type.undefined", "requests"]);
    bad("#: PythonPackages -> Any\nps: ps.numpi", &["type.no-attribute", "numpi"]);
    good(&file("pkgs.python3Packages ? numpi"));
    bad(&file("pkgs.python3Packages.buildPythonPackage { pname = 1; }"), &["type.mismatch", "String"]);
}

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
    assert!(
        Session::new(prelude())
            .check(&file, "1", None, Some("Packge"))
            .unwrap_err()
            .contains("there is no type Packge")
    );
}

/// Writes files to a directory of their own, and checks the first one.
fn files(tag: &str, files: &[(&str, &str)], ty: Option<&str>) -> Vec<String> {
    let dir = std::env::temp_dir().join(format!("rhizo-check-{tag}-{}", std::process::id()));
    for (name, text) in files {
        let file = dir.join(name);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, text).unwrap();
    }
    let (name, src) = files[0];
    let session = Session::new(prelude());
    let found = session.check(&parse(src).unwrap(), src, Some(&dir.join(name)), ty).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    let dir = dir.display().to_string();
    let show = |d: &rhizo_nix::Diagnostic| {
        let text = &src[d.start as usize..d.end as usize];
        format!("{}: {text}: {}", d.code, d.message.replace(&dir, "DIR"))
    };
    found.iter().map(show).collect()
}

#[test]
fn imports() {
    let check = |main: &str, other: &str| files("import", &[("main.nix", main), ("other.nix", other)], None);
    let typed = "#: { name : String, n? : Int } -> { out : Int }\n{ name, n ? 1 }: { out = n; }";
    assert_eq!(check("(import ./other.nix { name = \"a\"; }).out + 1", typed), [""; 0]);
    let wrong = check("(import ./other.nix { name = 1; }).ot", typed);
    assert_eq!(wrong.len(), 2, "{wrong:#?}");
    assert!(wrong[0].contains("expected String, found Int"), "{wrong:#?}");
    assert!(wrong[1].contains("no attribute 'ot'; did you mean 'out'?"), "{wrong:#?}");
    // Without types, by what it is.
    let plain = "let f = x: { a = [ x ]; }; in { inherit f; b = { c = 1; }; }";
    assert_eq!(check("(import ./other.nix).b.c + 1", plain), [""; 0]);
    let wrong = check("(import ./other.nix).b.d", plain);
    assert!(wrong.len() == 1 && wrong[0].contains("no attribute 'd'"), "{wrong:#?}");
    // Errors in it are its own, but not being able to read it isn't.
    assert_eq!(check("import ./other.nix", "zzz"), [""; 0]);
    assert_eq!(
        check("import ./other.nix", "1 +")[0],
        "type.import: ./other.nix: DIR/./other.nix:1:4: expected an expression, found the end of the file"
    );
    assert_eq!(check("import ./othr.nix", "1")[0], "type.no-file: ./othr.nix: there is no DIR/./othr.nix");
    // Files that import each other.
    assert_eq!(check("{ a = 1; b = (import ./other.nix).c; }", "{ c = (import ./main.nix).a; }"), [""; 0]);
    let dir = [("a/main.nix", "(import ../b).c"), ("b/default.nix", "{ c = 1; }")];
    assert_eq!(files("dir", &dir, None), [""; 0]);
}

#[test]
fn types_from_other_files() {
    let types =
        "#: type System = \"a\" | \"b\"\n#: type Two = { x : System, y : Input }\n#: type Input = Int\n{ }";
    let check = |main: &str| files("types", &[("main.nix", main), ("types.nix", types)], None);
    let import = "#: import System, Two from ./types.nix\n";
    assert_eq!(check(&format!("{import}#: Two\n{{ x = \"a\"; y = 1; }}")), [""; 0]);
    let wrong = check(&format!("{import}#: type Input = String\n#: Two\n{{ x = \"a\"; y = \"\"; }}"));
    assert!(wrong.len() == 1 && wrong[0].contains("expected Input, found \"\""), "{wrong:#?}");
    let wrong = check("#: import Systen from ./types.nix\n#: Systen\n1");
    assert_eq!(wrong, ["type.unknown-type: Systen: ./types.nix has no type Systen; did you mean 'System'?"]);
    // The names in `nixpkgs.types` can be used for other types.
    good("#: type Meta = Int\n#: type DrvArgs = Int\n#: DrvArgs\n1");
}

#[test]
fn paths_and_call_package() {
    let package = "{ lib, zlib, extra, level ? 1 }: { v = level; }";
    let check = |main: &str| files("path", &[("main.nix", main), ("p.nix", package)], None);
    let as_package = |main: &str| files("as", &[("main.nix", main), ("p.nix", package)], Some("Package"));
    assert!(as_package("import ./p.nix")[0].contains("it needs 'extra', which nixpkgs doesn't have"));
    assert_eq!(as_package("{ lib, zlib }@args: import ./p.nix (args // { extra = 1; })"), [""; 0]);
    assert_eq!(check("[ ./p.nix ../. (if builtins.pathExists ./q then ./q else 1) ]"), [""; 0]);
    assert_eq!(check("[ ./q ]"), ["type.no-file: ./q: there is no ./q"]);
    assert_eq!(check("x: [ (./p + \".nix\") (./p. + x + \"\") ]"), [""; 0], "the start of a name");
    assert_eq!(check("x: ./q + x"), ["type.no-file: ./q: there is no ./q"]);
    let with = |args: &str| {
        format!("#: {{ pkgs : Nixpkgs }} -> Any\n{{ pkgs }}: (pkgs.callPackage ./p.nix {{ {args} }})")
    };
    assert_eq!(check(&(with("extra = 1;") + ".v")), [""; 0]);
    assert_eq!(check(&(with("extra = 1;") + ".override")), [""; 0]);
    assert!(check(&with(""))[0].contains("needs 'extra', which nixpkgs doesn't have"));
    assert!(check(&with("extra = 1; levle = 2;"))[0].contains("doesn't take 'levle'; did you mean 'level'?"));
}

#[test]
fn flakes() {
    let flake = "{
      inputs.nixpkgs.url = \"nixpkgs\";
      outputs = { self, nixpkgs, other }: let pkgs = nixpkgs.legacyPackages.x86_64-linux; in {
        packages.x86_64-linux.default = pkgs.hello;
        x = nixpkgs.lib.genAttrs [ \"a\" ] (s: nixpkgs.legacyPackages.${s}.zlib);
      };
    }";
    assert_eq!(errors(flake, Some("Flake")), [""; 0]);
    one(&flake.replace("pkgs.hello", "pkgs.helo"), Some("Flake"), &["type.no-attribute: helo"]);
    one(&flake.replace("{s}.zlib", "{s}.zlb"), Some("Flake"), &["type.no-attribute: zlb"]);
    one(&flake.replace("lib.genAttrs", "lib.genAttr"), Some("Flake"), &["type.misspelt: genAttr"]);
}

/// `php*` in `nixpkgs.types` is every version of `php`.
#[test]
fn versions_of_a_package() {
    let typo = |php: &str| {
        format!(
            "#: {{ pkgs : Nixpkgs }} -> Any\n{{ pkgs }}:\npkgs.{php}.buildComposerProject2 {{ vendorHsh = \"\"; }}"
        )
    };
    bad(&typo("php"), &["type.misspelt", "vendorHash"]);
    bad(&typo("php_8_4"), &["type.misspelt", "vendorHash"]);
    bad(&typo("phpstan"), &["type.no-attribute", "buildComposerProject2"]);
}

/// Options as rhizo gets them from NixOS.
fn options() -> Options {
    use OptionType::*;
    let set =
        |all: Vec<(&str, Options)>| Options::Set(all.into_iter().map(|(n, o)| (n.to_owned(), o)).collect());
    let is = |ty| Options::Option { ty, applied: false };
    let simple = |name: &str| Simple(name.to_owned());
    let optional = |name: &str| Either(vec![simple("null"), simple(name)]);
    let host = set(vec![("forceSSL", is(simple("bool"))), ("root", is(optional("path")))]);
    let settings = set(vec![("server", set(vec![("port", is(simple("int")))]))]);
    let web = set(vec![
        ("enable", is(simple("bool"))),
        ("package", is(simple("drv"))),
        ("ports", is(List(Box::new(simple("int"))))),
        ("level", is(Enum(vec!["low".into(), "high".into()]))),
        ("dates", is(Coerced(Box::new([simple("str"), List(Box::new(simple("str")))])))),
        ("hosts", is(Attrs(Box::new(Submodule(Box::new(host), false))))),
        ("settings", is(Submodule(Box::new(settings), true))),
        ("user", Options::Option { ty: optional("str"), applied: true }),
    ]);
    let etc = is(Attrs(Box::new(simple("str"))));
    set(vec![("services", set(vec![("web", web)])), ("environment", set(vec![("etc", etc)]))])
}

/// The errors in the body of a module of NixOS.
fn module(ty: &str, body: &str) -> Vec<String> {
    let src = format!("{{ config, lib, pkgs, ... }}:\nlet cfg = config.services.web; in {{ {body} }}");
    let file = parse(&src).unwrap_or_else(|e| panic!("{}: {src}", e.message));
    let options = Arc::new(LazyLock::new(Box::new(|| Some(options())) as Box<dyn FnOnce() -> _ + Send>));
    let names = Names { options: Some(options), ..names() };
    let found = Session::new(Prelude::new(Some(&names))).check(&file, &src, None, Some(ty)).unwrap();
    found.iter().map(|d| format!("{}: {}", d.code, d.message)).collect()
}

#[test]
fn modules() {
    let good = [
        "services.web = { enable = true; package = pkgs.hello; ports = [ 80 ]; level = \"low\"; };",
        "services.web = lib.mkIf cfg.enable { ports = lib.mkForce [ 80 ]; };",
        "services.web = lib.mkMerge [ { enable = true; } (lib.mkIf cfg.enable { ports = [ 1 ]; }) ];",
        "services.web.hosts.\"a.b\" = { forceSSL = true; root = ./.; };",
        "services.web.hosts.a = { name, ... }: { root = name; };",
        // One value may be turned into another.
        "services.web.dates = \"weekly\"; environment.etc.a = lib.concatStringsSep \",\" cfg.dates;",
        // Settings that have no option, at any depth.
        "services.web.settings = { other = 1; server.name = \"a\"; server.port = 1; };",
        // It isn't known what `apply` makes of it.
        "environment.etc.a = cfg.user.name;",
        "options.services.new.enable = lib.mkEnableOption \"new\"; config = lib.mkIf cfg.enable { };",
        "imports = [ ./other.nix { services.web.enable = true; } ]; _module.args.a = 1;",
        "environment.etc.a = if cfg.hosts.a.root == null then \"\" else \"${cfg.hosts.a.root}\";",
    ];
    let bad = [
        ("services.web.ports = [ \"80\" ];", "expected Int, found \"80\""),
        ("services.web.enable = lib.mkDefault \"yes\";", "expected Bool, found \"yes\""),
        ("services.web = lib.mkIf cfg.enable { ports = 80; };", "expected [Int], found Int"),
        ("services.web = lib.mkMerge [ { ports = 80; } ];", "expected [Int], found Int"),
        ("services.web = lib.mkIf cfg.enabel { };", "config.services.web has no attribute 'enabel'"),
        ("services.web.level = \"middle\";", "expected \"low\" | \"high\", found \"middle\""),
        ("services.web.hosts.a.forceSLL = true;", "'forceSLL' is not expected; did you mean 'forceSSL'?"),
        ("services.web.settings.server.port = \"1\";", "expected Int, found \"1\""),
        ("environment.etc.a = \"${cfg.ports}\";", "can't be put in a string"),
        ("services.web.package = pkgs.helo;", "did you mean 'hello'?"),
        ("imports = [ { services.web.ports = 80; } ];", "expected [Int], found Int"),
        ("config = { services.web.ports = 80; };", "expected [Int], found Int"),
    ];
    for ty in ["NixosModule", "NixpkgsModule"] {
        for body in good {
            assert_eq!(module(ty, body), [""; 0], "{body}");
        }
    }
    for (body, part) in bad {
        let found = module("NixpkgsModule", body);
        assert!(found.len() == 1 && found[0].contains(part), "{body}: {found:#?}");
    }
    // Modules of other people have options and packages that we don't know.
    let own = "services.mine.enable = true; services.web.new = pkgs.mine; environment.etc.a = config.mine;";
    assert_eq!(module("NixosModule", own), [""; 0]);
    assert_eq!(module("NixpkgsModule", own).len(), 4);
    let found = module("NixosModule", "services.web.enabel = true; services.web.ports = 80;");
    assert!(
        found.len() == 2 && found[0].contains("misspelt 'enable'") && found[1].contains("expected [Int]")
    );
}

#[test]
fn modules_in_flakes_and_tests() {
    let flake = |body: &str| {
        format!(
            "{{ outputs = {{ self, nixpkgs }}: {{ nixosConfigurations.a = nixpkgs.lib.nixosSystem {{
              modules = [ ./a.nix {{ {body} }} ({{ lib, ... }}: {{ }}) ]; }}; }}; }}"
        )
    };
    assert_eq!(errors(&flake("a.b = 1; imports = [ ./b.nix ];"), Some("Flake")), [""; 0]);
    one(&flake("imports = 1;"), Some("Flake"), &["expected [NixosModule], found Int"]);
    let test = "{ lib, ... }: { name = \"a\"; nodes.a = { pkgs, ... }: { }; testScript = \"\"; }";
    assert_eq!(errors(test, Some("Any -> NixosTest")), [""; 0]);
    let wrong = test.replace("{ };", "{ imports = 1; };");
    one(&wrong, Some("Any -> NixosTest"), &["expected [NixosModule], found Int"]);
}

/// In files without types, only what is wrong whatever the values are.
#[test]
fn either_type() {
    let ty = "{ x : Null | String, list : [Null | String], ... } -> [String]";
    for body in ["list", "[ x ]", "builtins.filter (s: s != null) list"] {
        let src = format!("{{ x, list, ... }}: {body}");
        assert_eq!(errors(&src, Some(ty)), [""; 0], "{src}");
    }
    one("{ x, list, ... }: [ x 1 ]", Some(ty), &["expected String, found Int"]);
    good(&format!("#: {ty}\n{{ x, list, ... }}: builtins.filter (s: s != null) list"));
    bad(&format!("#: {ty}\n{{ x, list, ... }}: list"), &["expected String, found Null"]);
}
