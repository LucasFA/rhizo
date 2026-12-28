//! Differential tests of the parser against `nix-instantiate --parse`. They
//! skip (and say so) when `nix` is not on `PATH`.
//!
//! `RHIZO_PARITY_NIXPKGS=0` skips the one that parses all of nixpkgs.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

fn have_nix() -> bool {
    let ok = Command::new("nix").arg("--version").output().is_ok_and(|o| o.status.success());
    if !ok {
        eprintln!("skipping: nix not found");
    }
    ok
}

fn home() -> String {
    std::env::var("HOME").unwrap_or_default()
}

fn ours(file: &Path) -> Result<String, String> {
    let src = std::fs::read(file).map_err(|e| e.to_string())?;
    let src = String::from_utf8(src).map_err(|_| "not UTF-8")?;
    let parsed = rhizo_nix::parse(&src).map_err(|e| {
        let (line, column) = rhizo_nix::position(&src, e.span.start);
        format!("{line}:{column}: {}", e.message)
    })?;
    Ok(rhizo_nix::show(&parsed.root, file.parent().unwrap().to_str().unwrap(), &home()))
}

/// What Nix makes of the files, one line each, or `None` if one is refused.
fn theirs(files: &[PathBuf]) -> Option<Vec<String>> {
    let mut cmd = Command::new("nix-instantiate");
    cmd.args(["--parse", "--extra-experimental-features", "pipe-operators"]).args(files);
    let out = cmd.output().unwrap();
    let text = out.status.success().then(|| String::from_utf8(out.stdout).unwrap())?;
    let lines: Vec<_> = text.lines().map(str::to_owned).collect();
    assert_eq!(lines.len(), files.len());
    Some(lines)
}

/// Compares files, a batch at a time, and returns the differences.
fn compare(files: &[PathBuf]) -> Vec<String> {
    let their_lines = match theirs(files) {
        Some(lines) => lines.into_iter().map(Some).collect(),
        None if files.len() == 1 => vec![None],
        None => {
            let (a, b) = files.split_at(files.len() / 2);
            return [compare(a), compare(b)].concat();
        }
    };
    let mut bad = Vec::new();
    for (file, theirs) in files.iter().zip(their_lines) {
        let path = file.display();
        match (ours(file), theirs) {
            (Ok(a), Some(b)) if a != b => {
                let at = a.bytes().zip(b.bytes()).take_while(|(a, b)| a == b).count();
                let around = |s: &str| {
                    let from = &s.as_bytes()[at.saturating_sub(60)..];
                    String::from_utf8_lossy(&from[..from.len().min(120)]).into_owned()
                };
                bad.push(format!("{path}:\n  rhizo: {}\n  nix:   {}", around(&a), around(&b)));
            }
            (Ok(_), None) => bad.push(format!("{path}: only Nix refuses it")),
            (Err(e), Some(_)) => bad.push(format!("{path}: only rhizo refuses it: {e}")),
            _ => {}
        }
    }
    bad
}

/// Runs `f` on a thread with enough stack for deeply nested expressions.
fn with_stack<T: Send>(f: impl FnOnce() -> T + Send) -> T {
    std::thread::scope(|s| {
        std::thread::Builder::new().stack_size(256 << 20).spawn_scoped(s, f).unwrap().join().unwrap()
    })
}

fn nix_files(dir: &Path, found: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            nix_files(&entry.path(), found);
        } else if kind.is_file() && entry.path().extension().is_some_and(|e| e == "nix") {
            found.push(entry.path());
        }
    }
}

#[test]
fn nixpkgs_parses_as_in_nix() {
    if !have_nix() {
        return;
    }
    if std::env::var("RHIZO_PARITY_NIXPKGS").as_deref() == Ok("0") {
        return eprintln!("skipping: RHIZO_PARITY_NIXPKGS=0");
    }
    let out = Command::new("nix").args(["eval", "--raw", "nixpkgs#path"]).output().unwrap();
    assert!(out.status.success());
    let mut files = Vec::new();
    nix_files(Path::new(std::str::from_utf8(&out.stdout).unwrap()), &mut files);
    assert!(files.len() > 30_000, "only {} files", files.len());
    let batches: Vec<_> = files.chunks(400).collect();
    let (next, bad) = (AtomicUsize::new(0), Mutex::new(Vec::new()));
    let work = || {
        while let Some(batch) = batches.get(next.fetch_add(1, Ordering::Relaxed)) {
            let found = compare(batch);
            bad.lock().unwrap().extend(found);
        }
    };
    std::thread::scope(|s| {
        for _ in 0..std::thread::available_parallelism().map_or(4, |n| n.get()) {
            s.spawn(|| with_stack(work));
        }
    });
    let bad = bad.into_inner().unwrap();
    let shown = bad.iter().take(20).cloned().collect::<Vec<_>>().join("\n");
    assert!(bad.is_empty(), "{} of {} files differ:\n{shown}", bad.len(), files.len());
}

/// Corners of the syntax that nixpkgs may not have.
#[test]
fn corner_cases_parse_as_in_nix() {
    if !have_nix() {
        return;
    }
    let cases = [
        // Precedence.
        "a -> b -> c || d && e == f // g // h ++ i ++ j",
        "!a + b == c",
        "!a ? b",
        "-a ? b",
        "a + !b + c",
        "a * !b + c == d",
        "- -a",
        "-a.b c",
        "!(!a)",
        "a == b == c",
        "a < b < c",
        "a < b == c < d",
        "a == b != c",
        "a ? b ? c",
        "a ? b.\"c\".${d} || e",
        "a - b - c * d / e",
        "a <= b",
        "a >= b",
        "a > b",
        "f x: x",
        "a + x: x",
        "a -> x: x",
        "[ x: x ]",
        "a <| b <| c",
        "a |> b |> c",
        "a |> b <| c",
        "a <| b |> c",
        "x |> f a",
        "f a <| x",
        "a || b |> c",
        // Application, selection and `or`.
        "f a b",
        "(f a) b",
        "f (a b)",
        "a.b.c or d e",
        "a.b or c.d or e",
        "map or [ ]",
        "f a or b",
        "a.or",
        "{ or = 1; }.or",
        "[ a or b ]",
        "let or = 1; in or",
        "a.\"b\".${\"c\"}",
        "a.${b}.c",
        "f -1",
        "f - 1",
        "f-1",
        // Functions.
        "{ }: 1",
        "{ }",
        "{ } @ a: 1",
        "a @ { }: 1",
        "{ a }: a",
        "{ a, }: a",
        "{ a, b ? a, ... } @ c: c",
        "{ ... }: 1",
        "{ a, ... , b }: 1",
        "{ a, a }: 1",
        "a @ { a }: 1",
        "{ a ? 1 }",
        "{ a }",
        "a: b: a",
        "x:x",
        "{ , }: 1",
        "{ or }: 1",
        "or: 1",
        // Sets.
        "{ a.b = 1; a.c = 2; }",
        "{ a = { b = 1; }; a.c = 2; }",
        "{ a.b = 1; a = { c = 2; }; }",
        "{ a.b = 1; a.b = 2; }",
        "{ a = 1; a.b = 2; }",
        "{ a = 1; inherit a; }",
        "{ a = rec { b = 1; }; a.c = b; }",
        "{ a.b = 1; a = rec { c = b; }; }",
        "{ a = rec { x = 1; }; a = { y = 2; }; }",
        "{ inherit a b; inherit (c) d e; inherit (f) g; inherit; inherit (h); }",
        "{ inherit \"a b\" ${\"c\"}; }",
        "{ inherit ${a}; }",
        "{ inherit (a) b; x.y = 1; x = { inherit (c) d; }; }",
        "{ x = { inherit (c) d; }; x = { inherit (e) f; }; }",
        "{ ${a} = 1; ${a}.b = 2; c.${d}.e = 3; \"f\" = 4; \"g${h}\" = 5; ${\"i\"} = 6; }",
        "{ \"if\" = 1; \"a.b\" = 2; \"\" = 3; \"1\" = 4; a' = 5; a-b = 6; _ = 7; \"é\" = 8; }",
        "rec { }",
        "rec { a = 1; b.c = a; }",
        "let { a = 1; body = a; }",
        "let { a = 1; }.b",
        "let ${a} = 1; in 2",
        "let a.b = 1; a.c = 2; in a",
        "let in 1",
        "let a = 1 in a",
        "{ a = 1 }",
        "{ a }: { inherit a; }",
        "{ (a) = 1; }",
        // Numbers.
        "1",
        "007",
        "9223372036854775807",
        "9223372036854775808",
        "1.5",
        "1.",
        ".5",
        "0.5",
        "00.5",
        "1e5",
        "1.e5",
        "1.5e-7",
        "1.5E+30",
        "123456789.0",
        "0.0001",
        "0.00001234567",
        "100000.0",
        "1000000.0",
        "1.0",
        "1.2.3",
        "[ 1.5.5 ]",
        "1.5e",
        "1.a",
        "0.0",
        "01.5",
        "1.9999999",
        // Paths and URLs.
        "./a",
        "a/b",
        "a/b/",
        "./.",
        "../a/./b/../c",
        "/",
        "/a",
        "/a/",
        "a//b",
        "a/${b}",
        "a/${b}/c",
        "./${a}b/c${d}/e",
        "./a${b}",
        "/${a}",
        "~/a",
        "~/${a}",
        "~a",
        "./a/${b}/",
        "./a b",
        "a/b.c",
        "a.b/c",
        "1/2",
        "1 / 2",
        "a/ b",
        "<a>",
        "<a/b>",
        "< a>",
        "<a/>",
        "a <b> c",
        "x: <b>",
        "http://a.b/c?d=e",
        "a:b",
        "a: b",
        "a:",
        "a+b:c",
        "./a:b",
        "[ ./a ./b ]",
        "[./a./b]",
        "./a.${b}.c",
        "{ a = ./b; }",
        "./a//b",
        "/a/../..",
        "a/b/${c}d/",
        // Strings.
        r#""""#,
        r#""a""#,
        r#""a${b}""#,
        r#""${a}""#,
        r#""${a}${b}c""#,
        r#""$a $$ $${a} \${a} $\{a}""#,
        r#""$""#,
        r#""a$""#,
        r#""$$""#,
        r#""$${a}""#,
        r#""$$${a}""#,
        r#""\n\r\t\\\"\a\$""#,
        "\"a\r\nb\rc\"",
        "\"a",
        "\"a${\"",
        r#""\""#,
        r#""${"${"a"}"}""#,
        r#""${{ a = "}"; }.a}""#,
        "\"é${a}\\é$é\"",
        "\"\t\"",
        r#""$\""#,
        r#""a$\"b""#,
        // Indented strings.
        "''''",
        "''a''",
        "'' a''",
        "''\n  a\n  b\n''",
        "''\n  a\n    b\n  ''",
        "''\n    a\n  b\n      ''",
        "''  \n  a''",
        "''  \n\n  a\n\n   b''",
        "''a\n  b\n    c''",
        "''\n  ${a}\n  b''",
        "''\n  a\n  ${b}\n ''",
        "''\n   ''$a\n  b''",
        "''\n   '''a\n  b''",
        "''\n   ''\\n a\n  b''",
        "''$''",
        "''$$''",
        "''$${a}''",
        "''$'''a''",
        "''a'b'c''",
        "'''${a}''",
        "'''''${a}''",
        "''''${a}''",
        "''a'''${b}''",
        "''\n\ta\n\tb''",
        "''\n  \ta\n  b''",
        "''a'${b}''",
        "''\n  a\n  \n  b\n    ''",
        "''\n  a${b}\n    \n''",
        "''a",
        "''\n    ''",
        "''  ''",
        "''\n  ''\\ x''",
        "''${a}''",
        "''${a}${b}''",
        "''\n  a\r\n  b\r\n''",
        "''é$é'é''",
        "''\n ${a}\n''",
        "''\n  a\n${b}''",
        "''\n  ''\\n''\\n''",
        "''    ${a}    ''",
        // Comments and white space.
        "# a\n1 # b",
        "/* a */ 1 /* b */",
        "/**/ 1",
        "/***/ 1",
        "/* * / */ 1",
        "/* a",
        "1 /* a",
        "1 # a\r2",
        "a#b\n.c",
        "/** a */ x: x",
        "a /* b */ . /* c */ c",
        "",
        " ",
        "\u{feff}1",
        "1\u{a0}",
        "é",
        "\u{c}1",
        // The rest.
        "assert a; b",
        "with a; b",
        "with a; with b; c",
        "if a then b else c",
        "if a then if b then c else d else e",
        "if a then b",
        "(a)",
        "((a))",
        "()",
        "[ ]",
        "[ a (b c) [ d ] { } ]",
        "[ a b.c or d ]",
        "[ -1 ]",
        "[ if a then b else c ]",
        "__curPos",
        "__curPos.file",
        "a b)",
        "1 2",
        "a b: c",
        "a; b",
        "f { } { }",
        "f rec { } let { }",
        "f let a = 1; in a",
        "a |b",
        "a & b",
        "a = b",
        "a, b",
        "$a",
        "a $ b",
        "@",
        "a.",
        ".a",
        "a..b",
        "a ? ",
        "a ? 1",
        "a.1",
        "\"a\".b",
        "[ ] ++ [ ].a",
        "x: { a = x; }.a",
        "(x: x) 1",
        "(assert a; b)",
        "a (x: x) b",
        "null true false",
        "!",
        "-",
        "a ! b",
        "a.b-c",
        "a.b - c",
        "assert a; assert b; c",
        "a !b",
    ];
    let dir = std::env::temp_dir().join(format!("rhizo-parse-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut files = Vec::new();
    for (i, case) in cases.iter().enumerate() {
        let file = dir.join(format!("{i:03}.nix"));
        // Nix also refuses undefined variables, but not under a `with`.
        std::fs::write(&file, format!("with {{ }};\n{case}")).unwrap();
        files.push(file);
    }
    let bad = std::thread::scope(|s| {
        let parts: Vec<_> = files.chunks(files.len().div_ceil(4)).collect();
        let threads: Vec<_> = parts.into_iter().map(|p| s.spawn(move || compare(p))).collect();
        threads.into_iter().flat_map(|t| t.join().unwrap()).collect::<Vec<_>>()
    });
    std::fs::remove_dir_all(&dir).unwrap();
    let source = |s: &String| {
        let i: usize = s.split(".nix").next().unwrap().rsplit('/').next().unwrap().parse().unwrap();
        format!("{:?}: {s}", cases[i])
    };
    let shown: Vec<_> = bad.iter().map(source).collect();
    assert!(bad.is_empty(), "{} differ:\n{}", bad.len(), shown.join("\n"));
}

/// The checker knows every builtin, and which of them need no `builtins.`.
#[test]
fn builtins_are_those_of_nix() {
    if !have_nix() {
        return;
    }
    let names = "builtins.concatStringsSep \"\\n\" (builtins.attrNames builtins)";
    let out = Command::new("nix").args(["eval", "--raw", "--expr", names]).output().unwrap();
    let names = String::from_utf8(out.stdout).unwrap();
    assert!(names.lines().count() > 100, "{}", String::from_utf8_lossy(&out.stderr));
    let session = rhizo_nix::Session::new(rhizo_nix::Prelude::new(None));
    let known =
        |src: &str| session.check(&rhizo_nix::parse(src).unwrap(), src, None, None).unwrap().is_empty();
    let global = |src: &str| {
        let out = Command::new("nix-instantiate").args(["--parse", "-E", src]).output().unwrap();
        out.status.success()
    };
    let mut wrong = Vec::new();
    for name in names.lines() {
        if !known(&format!("builtins.{name}")) {
            wrong.push(format!("builtins.{name} is not known"));
        }
        for src in [name.to_owned(), format!("__{name}")] {
            if known(&src) != global(&src) {
                wrong.push(format!("{src}: known {}, in Nix {}", known(&src), global(&src)));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}
