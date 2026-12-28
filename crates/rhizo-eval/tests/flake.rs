//! Differential tests of flakes against `nix eval`. They skip (and say so)
//! when `nix` is not on `PATH`.

use rhizo_core::flake_ref::Attrs;
use rhizo_core::json::Json;
use rhizo_core::{flake_lock, nar};
use rhizo_eval::{Options, Source, run};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> TempDir {
        let dir = std::env::temp_dir().join(format!("rhizo-eval-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        TempDir(dir.canonicalize().unwrap())
    }

    fn write(&self, path: &str, text: &str) {
        let path = self.0.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn nix(args: &[&str]) -> Result<String, String> {
    let out = Command::new("nix")
        .args(["--extra-experimental-features", "nix-command flakes"])
        .args(args)
        .output()
        .map_err(|e| e.to_string())?;
    let text = |bytes| String::from_utf8(bytes).unwrap().trim().to_owned();
    if out.status.success() { Ok(text(out.stdout)) } else { Err(text(out.stderr)) }
}

/// Only what the test itself wrote.
fn fetch(locked: &Attrs) -> Result<PathBuf, String> {
    let path = PathBuf::from(locked["path"].as_str().unwrap());
    let hash = format!("sha256-{}", rhizo_core::base64::encode(&nar::hash_path(&path).unwrap().0));
    if locked["narHash"].as_str() == Some(&hash) { Ok(path) } else { Err(format!("{hash} instead")) }
}

/// A lock file has to be for the inputs that `flake.nix` has now.
#[test]
fn stale_locks_are_noticed() {
    let dir = TempDir::new("stale");
    let github =
        |name: &str| format!(r#""original": {{ "type": "github", "owner": "o", "repo": "{name}" }}"#);
    let lock = format!(
        r#"{{ "version": 7, "root": "root", "nodes": {{
            "root": {{ "inputs": {{ "a": "a", "b": [ "a", "b" ], "nixpkgs": "nixpkgs" }} }},
            "a": {{ "inputs": {{ "b": "b", "c": [ "nixpkgs" ] }}, {} }},
            "b": {{ {} }},
            "nixpkgs": {{ "original": {{ "type": "indirect", "id": "nixpkgs" }} }} }} }}"#,
        github("a"),
        github("b")
    );
    let locked = Attrs::from([("narHash".into(), Json::String(format!("sha256-{}=", "A".repeat(43))))]);
    let source = Source {
        store_path: "/nix/store/00000000000000000000000000000000-source".into(),
        path: dir.0.clone(),
        locked,
    };
    let b = "inputs.b.follows = \"a/b\";";
    let a = "inputs.a.url = \"github:o/a\";";
    for (inputs, args, problem) in [
        (format!("{a} {b}"), "self, a, b, nixpkgs", ""),
        (format!("{a} {b} inputs.nixpkgs.url = \"nixpkgs\";"), "...", ""),
        (
            format!("inputs.a = {{ type = \"github\"; owner = \"o\"; repo = \"a\"; }}; {b}"),
            "nixpkgs, ...",
            "",
        ),
        (format!("{a} {b} inputs.a.inputs.c.follows = \"nixpkgs\";"), "nixpkgs, ...", ""),
        (format!("{a} {b}"), "...", "input 'nixpkgs' is not in flake.nix"),
        (format!("{a} {b}"), "nixpkgs, more, ...", "input 'more' is not in flake.lock"),
        (
            format!("{b} inputs.a.url = \"github:o/a/main\";"),
            "nixpkgs, ...",
            "input 'a' is github:o/a/main, but in flake.lock it is github:o/a",
        ),
        (
            format!("{a} inputs.b.follows = \"a\";"),
            "nixpkgs, ...",
            "input 'b' follows 'a', but in flake.lock it follows 'a/b'",
        ),
        (
            format!("{a} {b} inputs.a.inputs.b.follows = \"nixpkgs\";"),
            "nixpkgs, ...",
            "input 'a/b' follows 'nixpkgs', but in flake.lock it does not follow anything",
        ),
        (
            format!("{a} {b} inputs.a.inputs.b.url = \"github:o/c\";"),
            "nixpkgs, ...",
            "input 'a/b' is github:o/c, but in flake.lock it is github:o/b",
        ),
    ] {
        dir.write("flake.nix", &format!("{{ {inputs} outputs = {{ {args} }}: {{ }}; }}"));
        let result = run(Options { pure: true, ..Options::default() }, |eval| {
            eval.flake(&source, "", Some(&lock)).map(drop).map_err(|e| (e.code, e.message))
        });
        match result {
            Ok(()) => assert_eq!(problem, "", "{inputs} {args}"),
            Err((code, message)) => {
                assert_eq!(code, "eval.flake-lock", "{message}");
                assert_eq!(message, format!("{problem}; `nix flake lock` updates it"));
            }
        }
    }
}

fn ours(dir: &Path, locked: Attrs, sub: &str, attr: &str) -> Result<String, String> {
    let source = Source {
        store_path: flake_lock::store_path(&locked).unwrap().to_string(),
        path: dir.to_owned(),
        locked,
    };
    let lock = std::fs::read_to_string(dir.join(sub).join("flake.lock")).ok();
    let options = Options { pure: true, fetch: Some(Arc::new(fetch)), ..Options::default() };
    run(options, |eval| {
        let v = eval.flake(&source, sub, lock.as_deref());
        let v = v.and_then(|flake| {
            let f = eval.eval_str(&format!("flake: builtins.toJSON flake.outputs.{attr}"), "/")?;
            eval.to_text(&eval.call_with(&f, &flake)?)
        });
        v.map_err(|e| eval.explain(&e))
    })
}

#[test]
fn flakes_as_in_nix() {
    if nix(&["--version"]).is_err() {
        return eprintln!("skipping: nix not found");
    }
    let dir = TempDir::new("flake");
    let at = |name: &str| dir.0.join(name).display().to_string();
    dir.write("data/text", "some text\n");
    dir.write("lib/flake.nix", "{ outputs = { self }: { twice = x: x + x; name = \"lib\"; }; }");
    dir.write(
        "dep/flake.nix",
        &format!(
            "{{ inputs.lib.url = \"path:{}\"; inputs.data = {{ url = \"path:{}\"; flake = false; }};
               outputs = {{ self, lib, data }}: {{ four = lib.twice 2; text = builtins.readFile (data + \"/text\"); }}; }}",
            at("lib"),
            at("data")
        ),
    );
    dir.write(
        "root/flake.nix",
        &format!(
            r#"{{
              inputs.lib.url = "path:{}";
              inputs.dep.url = "path:{}";
              inputs.dep.inputs.lib.follows = "lib";
              inputs.sub.url = "path:./sub";
              outputs = inputs@{{ self, lib, dep, sub }}: {{
                values = [ (lib.twice 4) dep.four dep.text sub.up ];
                paths = [ "${{self}}" "${{./file}}" self.outPath dep.inputs.data.outPath sub.outPath sub.sourceInfo.outPath ];
                info = builtins.mapAttrs (_: i: builtins.removeAttrs (i.sourceInfo) [ "outPath" ]) inputs;
                names = map builtins.attrNames [ self dep sub dep.inputs.data ];
                same = dep.inputs.lib.outPath == lib.outPath;
                pure = [ (builtins.getEnv "HOME") (builtins ? currentSystem) (builtins.pathExists /etc) ];
                here = builtins.attrNames (builtins.readDir ./.);
                copied = toString (builtins.path {{ path = ./.; name = "x"; }});
                impure = builtins.readFile /etc/passwd;
                drv = (derivation {{ name = "x"; system = "y"; builder = ./file; src = self; }}).drvPath;
                missing = self.nothing;
              }};
            }}"#,
            at("lib"),
            at("dep")
        ),
    );
    dir.write("root/file", "contents");
    dir.write(
        "root/sub/flake.nix",
        "{ outputs = { self }: { up = builtins.readFile ./f + self.outPath; }; }",
    );
    dir.write("root/sub/f", "in sub");

    let root = format!("path:{}", at("root"));
    nix(&["flake", "lock", &root]).unwrap();
    for (sub, attrs) in [
        (
            "",
            &[
                "values", "paths", "info", "names", "same", "pure", "here", "copied", "impure", "drv",
                "missing",
            ][..],
        ),
        ("sub", &["up"]),
    ] {
        let flake_ref = if sub.is_empty() { root.clone() } else { format!("{root}?dir={sub}") };
        let metadata = nix(&["flake", "metadata", "--json", &flake_ref]).unwrap();
        let metadata = rhizo_core::json::parse(&metadata).unwrap();
        let locked = metadata.get("locked").and_then(Json::as_object).unwrap().clone();
        for attr in attrs {
            let own = ours(&dir.0.join("root"), locked.clone(), sub, attr);
            let theirs = nix(&["eval", "--json", &format!("{flake_ref}#{attr}")]);
            match (&own, &theirs) {
                (Ok(a), Ok(b)) => assert_eq!(a, b, "{attr}"),
                (Err(_), Err(_)) => assert!(matches!(*attr, "impure" | "missing"), "{attr}: {own:?}"),
                _ => panic!("{attr}: {own:?}, but in Nix {theirs:?}"),
            }
        }
    }
}
