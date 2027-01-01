//! Runs every command with `--json` and checks each line it prints against
//! `rhizo schema`. Tests skip (and say so) without `nix` or `bwrap`.

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

use rhizo_core::json::{self, Json};

const RHIZO: &str = env!("CARGO_BIN_EXE_rhizo");

fn run(args: &[&str]) -> String {
    let out = Command::new(args[0]).args(&args[1..]).output().expect("spawn");
    assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

/// Checks `v` against the parts of JSON Schema that the schema uses.
/// Another keyword is a panic, so that nothing in the schema is ignored.
fn validate(root: &Json, schema: &Json, v: &Json) -> Result<(), String> {
    let of_type = |t: &Json| match (t.as_str().expect("a type name"), v) {
        ("string", Json::String(_)) | ("boolean", Json::Bool(_)) | ("null", Json::Null) => true,
        ("array", Json::Array(_)) | ("object", Json::Object(_)) => true,
        ("integer", Json::Number(n)) => n.parse::<i64>().is_ok(),
        _ => false,
    };
    for (keyword, k) in schema.as_object().expect("a schema object") {
        let ok = match keyword.as_str() {
            "description" => true,
            "$ref" => {
                let name = k.as_str().and_then(|r| r.strip_prefix("#/$defs/")).expect("a local $ref");
                validate(root, definition(root, name), v)?;
                true
            }
            "const" => k == v,
            "enum" => k.as_array().unwrap().contains(v),
            "type" => k.as_array().map_or_else(|| of_type(k), |ts| ts.iter().any(of_type)),
            "required" => k.as_array().unwrap().iter().all(|k| v.get(k.as_str().unwrap()).is_some()),
            "items" => {
                v.as_array().into_iter().flatten().try_for_each(|x| validate(root, k, x))?;
                true
            }
            "properties" => {
                for (name, s) in k.as_object().unwrap() {
                    if let Some(x) = v.get(name) {
                        validate(root, s, x).map_err(|e| format!("{name}: {e}"))?;
                    }
                }
                true
            }
            "additionalProperties" => {
                let known = schema.get("properties");
                for (name, x) in v.as_object().into_iter().flatten() {
                    match k {
                        _ if known.is_some_and(|p| p.get(name).is_some()) => {}
                        Json::Bool(false) => return Err(format!("unexpected property {name}")),
                        s => validate(root, s, x).map_err(|e| format!("{name}: {e}"))?,
                    }
                }
                true
            }
            other => panic!("the validator doesn't know {other}"),
        };
        if !ok {
            return Err(format!("{} is not {keyword} {}", v.dump(), k.dump()));
        }
    }
    Ok(())
}

fn definition<'a>(root: &'a Json, name: &str) -> &'a Json {
    root.get("$defs").and_then(|d| d.get(name)).unwrap_or_else(|| panic!("no definition of {name}"))
}

struct Checker {
    schema: Json,
    dir: PathBuf,
    /// The kinds of lines printed so far.
    seen: RefCell<BTreeSet<String>>,
}

impl Checker {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("rhizo-json-{tag}-{}", std::process::id()));
        rhizo_core::nar::remove_tree(&dir).unwrap();
        fs::create_dir_all(&dir).unwrap();
        let schema = json::parse(&run(&[RHIZO, "schema"])).unwrap();
        Self { schema, dir, seen: RefCell::default() }
    }

    /// The kinds of lines that `command` can print, by definition name.
    fn kinds(&self, command: &str) -> Vec<&str> {
        let lines = self.schema.get("commands").and_then(|c| c.get(command)?.get("oneOf")?.as_array());
        let lines = lines.unwrap_or_else(|| panic!("{command} is not in the schema"));
        lines.iter().map(|r| r.get("$ref").unwrap().as_str().unwrap().rsplit('/').next().unwrap()).collect()
    }

    /// Runs `rhizo <command> --json <args>`, checks the exit code, and checks
    /// that every line is exactly one of the kinds the command can print.
    fn check(&self, command: &str, args: &[&str], code: i32) -> Vec<Json> {
        let out = Command::new(RHIZO)
            .args(command.split(' '))
            .arg("--json")
            .args(args)
            .env("XDG_CACHE_HOME", self.dir.join("cache"))
            .env("XDG_DATA_HOME", self.dir.join("data"))
            .output()
            .unwrap();
        let text = String::from_utf8(out.stdout).unwrap();
        let context = format!("{command} {args:?}:\n{text}{}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(out.status.code(), Some(code), "{context}");
        assert!(!text.is_empty(), "{context}");
        let mut lines = Vec::new();
        for line in text.lines() {
            let v = json::parse(line).unwrap_or_else(|e| panic!("{e}: {line}"));
            let results: Vec<_> = self
                .kinds(command)
                .into_iter()
                .map(|k| (k, validate(&self.schema, definition(&self.schema, k), &v)))
                .collect();
            let matching: Vec<&str> = results.iter().filter(|(_, r)| r.is_ok()).map(|(k, _)| *k).collect();
            assert_eq!(matching.len(), 1, "{line}\n{results:#?}\n{context}");
            self.seen.borrow_mut().insert(format!("{command}: {}", matching[0]));
            lines.push(v);
        }
        lines
    }

    fn write(&self, name: &str, text: &str) -> String {
        let file = self.dir.join(name);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, text).unwrap();
        file.to_str().unwrap().to_owned()
    }
}

impl Drop for Checker {
    fn drop(&mut self) {
        let _ = rhizo_core::nar::remove_tree(&self.dir);
    }
}

fn text(v: &Json, k: &str) -> String {
    v.get(k).and_then(Json::as_str).unwrap_or_default().to_owned()
}

fn code(lines: &[Json]) -> &str {
    lines.last().and_then(|l| l.get("error")?.get("code")?.as_str()).unwrap_or("")
}

#[test]
fn offline_commands_match_the_schema() {
    let c = Checker::new("offline");
    let file = c.write("a file", "text");
    assert_eq!(c.check("nar hash", &[&file, &file], 0).len(), 2);
    assert_eq!(code(&c.check("nar hash", &["/nonexistent"], 2)), "cli.input");
    let lock = c.write(
        "flake.lock",
        r#"{"nodes": {
          "a": {"inputs": {"c": ["b"], "gone": []}, "locked": {"lastModified": 1, "narHash":
            "sha256-9v7b6pvlx1WyNgmmyRbquy/NZUev21epOQBK3x6jFUM=", "owner": "o", "repo": "r", "rev": "1", "type": "github"}},
          "b": {"flake": false, "locked": {"owner": "o", "repo": "r", "rev": "2", "type": "github"}},
          "root": {"inputs": {"a": "a", "b": "b"}}
        }, "root": "root", "version": 7}"#,
    );
    let lines = c.check("flake inputs", &[&lock], 0);
    let duplicates = lines.last().unwrap().get("summary").and_then(|s| s.get("duplicates")?.as_array());
    assert_eq!(duplicates.map(<[Json]>::len), Some(1));
    c.check("flake inputs", &[&file], 2);
    c.write("nixos/a.nix", "{ options.services.a = { }; config.services.a.b = 1; }");
    c.write("nixos/b/default.nix", "{ config, ... }: { services.a.b = 1;\n  x = config.services.a.c; }");
    c.write("nixos/b/broken.nix", "{ services.a");
    c.write("nixos/b/not-nix", "services.a");
    let nixos = c.dir.join("nixos").display().to_string();
    let lines = c.check("module rdeps", &["services.a", &nixos], 0);
    let uses: Vec<String> = lines[..lines.len() - 1]
        .iter()
        .map(|l| format!("{} {} {}", &text(l, "file")[nixos.len()..], text(l, "kind"), text(l, "option")))
        .collect();
    // What a module does with its own options is left out.
    let expected = [
        "/a.nix declares services.a",
        "/b/default.nix sets services.a.b",
        "/b/default.nix reads services.a.c",
    ];
    assert_eq!(uses, expected);
    let summary = lines.last().unwrap().get("summary").unwrap();
    assert_eq!(summary.get("unparsed").and_then(Json::as_array).map(<[Json]>::len), Some(1));
    c.check("module rdeps", &["services.none", &nixos], 1);
    assert_eq!(code(&c.check("module rdeps", &["services..a", &nixos], 2)), "cli.input");

    // Usage errors are JSON too, without the usage text.
    let e = c.check("closure", &["--no-such-option"], 2);
    assert_eq!(code(&e), "cli.input");
    assert!(!e[0].dump().contains("commands:"));
}

/// `module list` and its filters, in a small nixpkgs.
#[test]
fn modules_of_nixos() {
    let c = Checker::new("modules");
    let system = format!("{}-linux", std::env::consts::ARCH);
    let flake =
        "{ outputs = _: { legacyPackages.SYSTEM = { lib = { }; stdenv = { }; stdenvNoCC = { }; }; }; }";
    c.write("np/flake.nix", &flake.replace("SYSTEM", &system));
    let list =
        "[\n  ./i.nix\n  ./a.nix\n  ./b.nix\n  ./c.nix\n  ./d.nix\n  ./e\n  ./f.nix\n  ./g.nix\n  ./h.nix\n]";
    c.write("np/nixos/modules/module-list.nix", list);
    let module = |name: &str, more: &str| {
        let text = "{ config, lib, ... }: { options.services.NAME = { enable = 1; more = 2; }; MORE }";
        c.write(
            &format!("np/nixos/modules/{name}.nix"),
            &text.replace("NAME", &name[..1]).replace("MORE", more),
        );
    };
    // `a`, `d`, `f`, `g` and `h` have errors, `b` and `g` a maintainer, `b` and
    // `d` a test. `b` uses `c`, `e` uses `f`, and `h`, without options, `d`.
    let error = "config.services.a.more = lib.nope;";
    module("a", error);
    module("b", "meta.maintainers = [ 1 ]; config.services.c.enable = 1;");
    module("c", "");
    module("d", &error.replace(".a.", ".d."));
    module("e/default", "config.services.f.enable = 1;");
    module("f", &error.replace(".a.", ".f."));
    module("g", &format!("meta.maintainers = [ 1 ]; {}", error.replace(".a.", ".g.")));
    c.write("np/nixos/modules/h.nix", "{ lib, ... }: { config.services.d.more = lib.nope; }");
    c.write("np/nixos/modules/i.nix", "{ services.a");
    // Not in the list, so no module.
    c.write("np/nixos/modules/no-module.nix", "{ lib, ... }: lib.nope nope");
    c.write("np/nixos/tests/x.nix", "{ nodes.a.services = { b.enable = 1; d.enable = 1; }; }");
    let nixpkgs = format!("--nixpkgs=path:{}", c.dir.join("np").display());

    let all = c.check("module list", &[&nixpkgs], 0);
    let show = |l: &Json| {
        let [options, maintained, users, tests] =
            ["options", "maintained", "usedBy", "testedBy"].map(|k| l.get(k).unwrap().dump());
        let codes = l.get("errors").and_then(Json::as_array).unwrap().iter().map(|e| text(e, "code"));
        let codes = codes.collect::<String>();
        format!("{} {options} {maintained} {users} {tests} {codes}", text(l, "file"))
            .replace("nixos/modules/", "")
    };
    let expected = [
        r#"a.nix ["services.a"] false [] [] type.no-attribute"#,
        r#"b.nix ["services.b"] true [] ["nixos/tests/x.nix"] "#,
        r#"c.nix ["services.c"] false ["b.nix"] [] "#,
        r#"d.nix ["services.d"] false ["h.nix"] ["nixos/tests/x.nix"] type.no-attribute"#,
        r#"e/default.nix ["services.e"] false [] [] "#,
        r#"f.nix ["services.f"] false ["e/default.nix"] [] type.no-attribute"#,
        r#"g.nix ["services.g"] true [] [] type.no-attribute"#,
        "h.nix [] false [] [] type.no-attribute",
        "i.nix [] null [] [] syntax",
    ];
    assert_eq!(all[..all.len() - 1].iter().map(show).collect::<Vec<_>>(), expected);

    // The first letters of the modules that each has, and how many have errors.
    for (filters, listed, wrong) in [
        ("", "abcdefghi", 6),
        ("--unmaintained", "acdefh", 4),
        ("--untested", "acefg", 3),
        // `f` too, which only `e` uses, and `c`, which only `b` does,
        ("--unused", "abcefg", 3),
        // but `c` is used if `b` isn't in the list.
        ("--unmaintained --unused", "aef", 2),
        ("--untested --unused", "aefg", 3),
        ("--unmaintained --untested", "acef", 2),
        ("--unmaintained --untested --unused", "aef", 2),
        ("--errors", "adfghi", 6),
        ("--errors --unmaintained", "adfh", 4),
        // Errors come last: `f` stays unused without `e` in the list.
        ("--errors --unmaintained --untested --unused", "af", 2),
    ] {
        let args: Vec<&str> = filters.split_whitespace().chain([&*nixpkgs]).collect();
        let mut lines = c.check("module list", &args, 0);
        let summary =
            format!(r#"{{"summary":{{"listed":{},"modules":9,"withErrors":{wrong}}}}}"#, listed.len());
        assert_eq!(lines.pop().unwrap().dump(), summary, "{filters}");
        // Filters don't change what is said about a module.
        let first = |l: &Json| text(l, "file").replace("nixos/modules/", "")[..1].to_owned();
        let expected: Vec<&Json> =
            all[..all.len() - 1].iter().filter(|l| listed.contains(&first(l))).collect();
        assert_eq!(lines.iter().collect::<Vec<_>>(), expected, "{filters}");
    }

    // A file that isn't there is only a hint, and `c` has no errors.
    module("c", "imports = [ ./nowhere.nix ];");
    let found = c.check("module list", &["--errors", &nixpkgs], 0);
    assert!(found.iter().all(|l| l.get("hints").is_none() && !l.dump().contains("nixos/modules/c.nix")));
    let found = c.check("module list", &["--errors", "--hints", &nixpkgs], 0);
    let hints = |l: &Json| l.get("hints").and_then(Json::as_array).map_or(0, |h| h.len());
    let with: Vec<_> = found.iter().filter(|l| hints(l) > 0).collect();
    assert!(with.len() == 1 && text(with[0], "file") == "nixos/modules/c.nix", "{with:?}");
    assert_eq!(with[0].get("errors").map(Json::dump).as_deref(), Some("[]"));
    let summary = r#"{"summary":{"listed":7,"modules":9,"withErrors":6,"withHints":1}}"#;
    assert_eq!(found.last().unwrap().dump(), summary);
    module("c", "");

    let list = |args: &[&str]| {
        let mut list = Command::new(RHIZO);
        list.arg("module").args(args).arg(&nixpkgs).env("XDG_CACHE_HOME", c.dir.join("cache"));
        let out = list.output().unwrap();
        (out.status.code(), String::from_utf8(out.stdout).unwrap())
    };
    let (status, out) = list(&["list", "--errors"]);
    assert_eq!(status, Some(0));
    for part in [
        "nixos/modules/d.nix: services.d (no maintainer)\n  used by nixos/modules/h.nix\n  \
         tested by nixos/tests/x.nix\n  1:",
        "\nnixos/modules/g.nix: services.g (maintained)\n  1:",
        "\nnixos/modules/h.nix (no maintainer)\n  1:",
        "\nnixos/modules/i.nix (maintainer unknown)\n  1:",
        "\n6 of the 9 modules in NixOS are listed, and 6 of those have errors\n",
    ] {
        assert!(out.contains(part), "{part}: {out}");
    }

    for wrong in ["--all", "--broken", "services.a"] {
        assert_eq!(code(&c.check("module list", &[wrong, &nixpkgs], 2)), "cli.input");
    }
    for gone in ["neglected", "unmaintained", "broken"] {
        assert_eq!(list(&[gone]).0, Some(2), "{gone}");
    }
}

#[test]
fn every_kind_of_line_matches_the_schema() {
    if !Command::new("nix").arg("--version").output().is_ok_and(|o| o.status.success()) {
        return eprintln!("skipping: nix not found");
    }
    if std::env::var_os("RHIZO_BWRAP").is_none() && Command::new("bwrap").arg("--version").output().is_err() {
        return eprintln!("skipping: bwrap not found");
    }
    let c = Checker::new("all");
    let system = run(&["nix", "config", "show", "system"]);
    let flake = r#"{ outputs = _: let
      drv = name: script: extra: derivation ({
        inherit name; system = "SYSTEM"; builder = "/bin/sh"; args = [ "-c" script ];
      } // extra);
      src = drv "rhizo-json-src" "echo src > $out" {
        url = "https://example.org/dep-1.tar"; outputHashAlgo = "sha256"; outputHashMode = "flat";
        outputHash = "ef8aed55fba64258003f3479ff60a060ddb8301d170110a0d2dfa0ce4ea04eb3";
      };
      dep = drv "rhizo-json-dep-1" "echo dep > $out" { inherit src; patches = [ ./fix-CVE-2024-12345.patch ]; };
      old = drv "rhizo-json-dep-2" "echo old > $out" { };
      app = d: drv "rhizo-json-app" "echo building; echo ${d} > $out" { };
    in { packages.SYSTEM = {
      inherit dep; app = app dep; before = app old;
      fails = drv "rhizo-json-fails" "exit 1" { };
      refused = dep // { drvPath = throw "no"; };
      aborts = dep // { drvPath = abort "no"; };
    }; }; }"#;
    let flake_text = flake.replace("SYSTEM", &system);
    c.write("flake/flake.nix", &flake_text);
    c.write("flake/fix-CVE-2024-12345.patch", "");
    let flake = format!("path:{}", c.dir.join("flake").display());
    let (app, before) = (&*format!("{flake}#app"), &*format!("{flake}#before"));

    c.write("leaf/flake.nix", "{ outputs = _: { }; }");
    let leaf = c.dir.join("leaf").display().to_string();
    c.write("locks/flake.nix", &format!("{{ inputs.leaf.url = \"path:{leaf}\"; outputs = _: {{ }}; }}"));
    let locks = format!("path:{}", c.dir.join("locks").display());
    c.check("flake lock", &["--check", &locks], 1);
    let lines = c.check("flake lock", &[&locks], 0);
    assert_eq!(lines[0].get("input").and_then(Json::as_str), Some("leaf"));
    c.check("flake lock", &["--check", &locks], 0);
    assert_eq!(code(&c.check("flake lock", &["--update=nope", &locks], 1)), "eval.flake-lock");

    // `mid` was locked with `leaf`, and `far` with that `mid`.
    let path = |name: &str| format!("path:{}", c.dir.join(name).display());
    let with = |inputs: &str| format!("{{ inputs = {{ {inputs} }}; outputs = _: {{ }}; }}");
    c.write("mid/flake.nix", &with(&format!("leaf.url = \"{}\";", path("leaf"))));
    c.check("flake lock", &[&path("mid")], 0);
    c.write("far/flake.nix", &with(&format!("mid.url = \"{}\";", path("mid"))));
    c.check("flake lock", &[&path("far")], 0);
    c.write("other/flake.nix", "{ outputs = _: { other = 1; }; }");
    let far = format!("far.url = \"{}\"; other.url = \"{}\";", path("far"), path("other"));
    let replaced = |more: &str| {
        c.write("top/flake.nix", &with(&format!("{far} {more}")));
        c.check("flake lock", &[&path("top")], 0);
        let lines = c.check("flake follows", &[&c.dir.join("top").display().to_string()], 0);
        let (summary, lines) = lines.split_last().unwrap();
        assert!(summary.dump().contains(&format!("\"replaced\":{}", lines.len())), "{}", summary.dump());
        let text = |l: &Json, key: &str| l.get(key).and_then(Json::as_str).unwrap().to_owned();
        let show = |l: &Json| [text(l, "input"), text(l, "change"), text(l, "lockedBy")].join(" ");
        lines.iter().map(show).collect::<Vec<_>>()
    };
    assert_eq!(replaced(""), [""; 0]);
    let leaf = "far.inputs.mid.inputs.leaf.follows = \"other\";";
    assert_eq!(replaced(leaf), ["far/mid/leaf other-source far"]);
    // The new `mid` has a lock file, which says what it had.
    c.write("mid2/flake.nix", &with(&format!("leaf.url = \"{}\";", path("other"))));
    c.check("flake lock", &[&path("mid2")], 0);
    let mid = format!("far.inputs.mid.url = \"{}\";", path("mid2"));
    assert_eq!(replaced(&mid), ["far/mid other-source far"]);
    let both = format!("{mid} far.inputs.mid.inputs.leaf.url = \"{}\";", path("leaf"));
    assert_eq!(replaced(&both), ["far/mid other-source far", "far/mid/leaf other-source far/mid"]);

    let drv = run(&["nix", "eval", "--raw", &format!("{app}.drvPath")]);
    c.check("drv check", &["--closure", &drv], 0);
    c.check("drv check", &["/nonexistent.drv"], 1);
    c.check("rebuilds", &[app, "rhizo-json-dep"], 0);
    c.check("rebuilds", &[app, "nothing-like-this"], 1);

    let root = format!("--store-root={}", c.dir.join("root").display());
    let nowhere = "--cache=file:///nonexistent-rhizo-test-cache";
    let id = |lines: &[Json]| lines[0].get("plan").and_then(|p| p.get("id")?.as_str().map(str::to_owned));
    let plan = id(&c.check("build", &[&root, nowhere, "--dry-run", app], 0)).unwrap();
    let approved = format!("--plan={plan}");
    // Not for more, not elsewhere, and nothing is done.
    let elsewhere = format!("{root}2");
    for args in [&[&root, app, before][..], &[&elsewhere, app]] {
        let found = c.check("build", &[&[nowhere, &approved], args].concat(), 1);
        assert_eq!(code(&found), "plan.changed", "{found:?}");
        assert_ne!(id(&found), Some(plan.clone()));
    }
    assert!(!c.dir.join("root").exists() && !c.dir.join("root2").exists());
    c.check("build", &[&root, nowhere, &approved, app], 0);
    // It is done, so there is something else to do now: nothing.
    assert_eq!(code(&c.check("build", &[&root, nowhere, &approved, app], 1)), "plan.changed");
    c.check("build", &[&root, nowhere, app, before], 0);
    assert_eq!(code(&c.check("build", &[&root, nowhere, &format!("{flake}#fails")], 1)), "build.failed");
    c.check("closure", &[&root, "--offline", app], 0);
    let packages = c.check("sbom", &[&root, "--offline", app], 0);
    let dep = packages.iter().find(|p| p.get("root").map(Json::dump) == Some("false".into())).unwrap();
    let field = |k: &str| dep.get(k).unwrap().dump();
    assert_eq!(
        [field("name"), field("version"), field("fixes")],
        [r#""rhizo-json-dep""#, r#""1""#, r#"["CVE-2024-12345"]"#]
    );
    assert_eq!(field("patches"), r#"[{"name":"fix-CVE-2024-12345.patch","url":null}]"#);
    assert_eq!(
        field("sources"),
        r#"[{"hash":"sha256:ef8aed55fba64258003f3479ff60a060ddb8301d170110a0d2dfa0ce4ea04eb3","rev":null,"url":"https://example.org/dep-1.tar"}]"#
    );
    let bom = Command::new(RHIZO).args(["sbom", &root, "--offline", app]).output().unwrap().stdout;
    let bom = json::parse(&String::from_utf8(bom).unwrap()).unwrap();
    let part = &bom.get("components").and_then(Json::as_array).unwrap()[0];
    assert_eq!(part.get("name").and_then(Json::as_str), Some("rhizo-json-dep"));
    let app_uses = bom.get("dependencies").unwrap().dump();
    assert!(
        app_uses.contains(&format!(r#""dependsOn":[{}]"#, part.get("bom-ref").unwrap().dump())),
        "{app_uses}"
    );
    let value = c.check("eval", &[app], 0);
    assert_eq!(value[0].get("drvPath").and_then(Json::as_str), Some(&*drv));
    assert_eq!(code(&c.check("eval", &[&format!("{flake}#aborts.drvPath")], 1)), "eval.abort");
    c.check("why", &[&root, "--offline", app, "rhizo-json-dep"], 0);
    c.check("why", &[&root, "--offline", app, "nothing-like-this"], 1);
    c.check("diff", &[&root, "--offline", before, app], 0);

    assert_eq!(code(&c.check("lookup", &[&flake, "app"], 1)), "index.missing");
    c.check("index", &["--jobs=1", &flake], 0);
    c.check("index", &[&flake], 0);
    let found = c.check("lookup", &[&flake, "app"], 0);
    let path = found[0].get("outputs").and_then(|o| o.get("out")?.as_str()).unwrap();
    c.check("lookup", &[&flake, "refused", "aborts", "nosuch", path], 1);
    // The cache has a list for one of the packages.
    let flake_option = format!("--flake={flake}");
    assert_eq!(code(&c.check("provides", &[&flake_option, "tool"], 1)), "index.missing");
    let list = r#"{"version":1,"root":{"type":"directory","entries":{
        "bin":{"type":"directory","entries":{"tool":{"type":"regular"}}}}}}"#;
    c.write(&format!("lists/{}.ls", &path["/nix/store/".len()..][..32]), list);
    let lists = format!("--cache=file://{}", c.dir.join("lists").display());
    let listed = c.check("index", &["--files", &lists, &flake], 0);
    let counts = listed.last().and_then(|l| l.get("files")).unwrap().dump();
    assert!(counts.contains(r#""files":1,"paths":1,"unknown":"#), "{counts}");
    c.check("index", &["--files", "--cache=file:///nonexistent", &flake], 0);
    let found = c.check("provides", &[&flake_option, "/usr/bin/tool"], 0);
    assert_eq!(found[0].get("installables").map(Json::dump), Some(r#"["app^out"]"#.into()));
    c.check("provides", &[&flake_option, "tool", "ool"], 1);
    let found = c.check("search", &[&flake_option, "--most=1", "app"], 0);
    assert_eq!(found[0].get("attr").and_then(Json::as_str), Some("app"));
    c.check("search", &[&flake_option, "nosuch"], 1);

    c.write(
        "names/flake.nix",
        &r#"{ outputs = _: { legacyPackages.SYSTEM = { lib = { }; stdenv = { }; tool = { }; }; }; }"#
            .replace("SYSTEM", &system),
    );
    let names = format!("--nixpkgs=path:{}", c.dir.join("names").display());
    let typed = |name: &str, body: &str| c.write(name, &format!("#: {{ pkgs : Nixpkgs }} -> Any\n{body}"));
    let good = typed("good.nix", "{ pkgs }: pkgs.tool");
    c.check("check", &[&names, &good], 0);
    let broken = [typed("wrong.nix", "{ pkgs }:\n  pkgs.tolo"), c.write("syntax.nix", "1 +")];
    let found = c.check("check", &[&names, &broken[0], &good, &broken[1]], 1);
    let field = |i: usize, k: &str| found[i].get(k).map(Json::dump).unwrap_or_default();
    assert_eq!([field(0, "line"), field(0, "column"), field(0, "endColumn")], ["3", "8", "12"]);
    assert_eq!([field(0, "code"), field(1, "code")], [r#""type.no-attribute""#, r#""syntax""#]);
    // In the argument first, and then where it is used.
    let slip = c.write("slip.nix", "{ toool }:\n[ toool nothing ]");
    let found = c.check("check", &[&names, "--as=Package", "--fix", &slip], 1);
    let fixed: Vec<_> = found.iter().map(|d| d.get("fixed").map(Json::dump).unwrap_or_default()).collect();
    assert_eq!(fixed, ["true", "true", "", ""], "{found:?}");
    assert_eq!(fs::read_to_string(&slip).unwrap(), "{ tool }:\n[ tool nothing ]");
    assert_eq!(code(&c.check("check", &[&names, "--as=Nothing", &good], 2)), "cli.input");

    // The same derivation again, without its output path.
    let shown = json::parse(&run(&["nix", "derivation", "show", &drv])).unwrap();
    let app_drv = shown.get("derivations").unwrap().as_object().unwrap().values().next().unwrap().dump();
    let blank = app_drv.replace(path.trim_start_matches("/nix/store/"), "").replace("/nix/store/\"", "\"");
    let file = c.write("app.json", &blank.replace(r#"{"path":""}"#, "{}"));
    let added = c.check("drv add", &[&format!("--store-root={}", c.dir.join("add").display()), &file], 0);
    assert_eq!(added[0].get("drv").and_then(Json::as_str), Some(&*drv));
    let bad = c.write("bad.json", "{}");
    assert_eq!(code(&c.check("drv add", &[&root, &bad], 1)), "drv.json");

    // A signed cache with one path, for `substitute`, and for `build` to
    // substitute from.
    let key = c.write("key", &run(&["nix", "key", "generate-secret", "--key-name", "rhizo-json-1"]));
    let public = Command::new("nix")
        .args(["key", "convert-secret-to-public"])
        .stdin(fs::File::open(&key).unwrap())
        .output()
        .unwrap();
    let public = String::from_utf8(public.stdout).unwrap();
    let dep = run(&["nix", "build", "--no-link", "--print-out-paths", &format!("{flake}#dep")]);
    let cache = format!("file://{}", c.dir.join("nix-cache").display());
    run(&["nix", "copy", "--to", &format!("{cache}?secret-key={key}"), &dep]);
    let from = [format!("--cache={cache}"), format!("--trusted-key={}", public.trim())];
    let root = |n: &str| format!("--store-root={}", c.dir.join(n).display());
    c.check("substitute", &[&root("s"), &from[0], &from[1], &dep], 0);
    c.check("build", &[&root("b"), &from[0], &from[1], app], 0);
    assert_eq!(code(&c.check("substitute", &[&root("s"), &from[0], path], 1)), "cache.not-found");

    assert_eq!(c.check("installed", &[], 0).len(), 1);
    let planned = c.check("install", &["--dry-run", &from[0], &from[1], app], 0);
    let id = planned[0].get("plan").and_then(|p| p.get("id")).unwrap().as_str().unwrap().to_owned();
    let added = planned[1].get("package").unwrap();
    assert_eq!(added.get("kind").and_then(Json::as_str), Some("added"));
    assert!(matches!(added.get("before"), Some(Json::Null)));
    assert!(!c.dir.join("data").exists());
    c.check("install", &[&format!("--plan={id}"), &from[0], &from[1], app], 0);
    // What is installed is part of the plan.
    let again = c.check("install", &[&format!("--plan={id}"), &from[0], &from[1], app], 1);
    assert_eq!(code(&again), "plan.changed");
    // With an empty store, so that all has to be done again.
    rhizo_core::nar::remove_tree(&c.dir.join("data/rhizo/store")).unwrap();
    let same = c.check("upgrade", &[&from[0], &from[1]], 0);
    assert!(same.iter().all(|line| line.get("package").is_none()));
    let generation = same.last().unwrap().get("generation").unwrap();
    assert_eq!(generation.get("number").and_then(Json::as_u64), Some(1));
    let package = &generation.get("packages").unwrap().as_array().unwrap()[0];
    assert!(package.get("locked").unwrap().as_str().unwrap().contains("narHash="), "{}", package.dump());
    assert_eq!(code(&c.check("upgrade", &["nope"], 1)), "profile.none");
    let removed = c.check("remove", &["app"], 0);
    assert_eq!(removed[0].get("generation").and_then(|g| g.get("parent")?.as_u64()), Some(1));
    assert_eq!(code(&c.check("remove", &["app"], 1)), "profile.none");
    c.check("undo", &[], 0);
    assert_eq!(c.check("installed", &["--all"], 0).len(), 4);
    // The flake has another version now.
    let newer = flake_text.replace("rhizo-json-app", "rhizo-json-app-2");
    c.write("flake/flake.nix", &newer);
    let planned = c.check("upgrade", &["--dry-run", &from[0], &from[1]], 0);
    assert_eq!(
        planned[1].get("package").unwrap().dump(),
        r#"{"after":"2","before":"","kind":"changed","name":"app"}"#
    );

    // In the test's own cache, a path that nobody used since 1970.
    let old = format!("{}-old", "1".repeat(32));
    let old = c.write(&format!("cache/rhizo/store/nix/store/{old}"), "");
    let record = old.replace("/nix/store/", "/nix/var/rhizo/valid/") + ".narinfo";
    fs::create_dir_all(PathBuf::from(&record).parent().unwrap()).unwrap();
    fs::File::create(&record).unwrap().set_modified(std::time::UNIX_EPOCH).unwrap();
    let cleaned = c.check("clean", &["--older-than=7"], 0);
    assert_eq!(cleaned[0].get("path").and_then(Json::as_str), Some(&*old));
    assert!(cleaned.len() == 2 && !PathBuf::from(old).exists());

    // Together, that was every kind of line but the ones tested offline.
    let seen = c.seen.borrow();
    for command in c.schema.get("commands").unwrap().as_object().unwrap().keys() {
        if ["nar hash", "flake inputs", "module list", "module rdeps"].contains(&command.as_str()) {
            continue;
        }
        for kind in c.kinds(command) {
            let line = format!("{command}: {kind}");
            assert!(kind == "error" || seen.contains(&line), "no test prints {line}");
        }
    }
}
