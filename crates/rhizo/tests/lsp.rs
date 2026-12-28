//! `rhizo lsp`, as an editor talks to it.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use rhizo_core::json::{self, Json};

struct Editor {
    dir: PathBuf,
    server: Child,
    to: ChildStdin,
    from: BufReader<ChildStdout>,
}

impl Editor {
    fn start() -> Editor {
        let dir = std::env::temp_dir().join(format!("rhizo-lsp-{}", std::process::id()));
        fs::create_dir_all(dir.join("nixpkgs")).unwrap();
        let flake = r#"{ outputs = _: { legacyPackages.SYSTEM = {
          lib = { }; stdenv = { }; tool = { type = "derivation"; version = "1"; }; pythonThings = { numpy = 1; };
        }; }; }"#;
        let system = format!("{}-linux", std::env::consts::ARCH);
        fs::write(dir.join("nixpkgs/flake.nix"), flake.replace("SYSTEM", &system)).unwrap();
        let mut server = Command::new(env!("CARGO_BIN_EXE_rhizo"))
            .arg("lsp")
            .arg(format!("--nixpkgs=path:{}", dir.join("nixpkgs").display()))
            .env("XDG_CACHE_HOME", dir.join("cache"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let (to, from) = (server.stdin.take().unwrap(), BufReader::new(server.stdout.take().unwrap()));
        Editor { dir, server, to, from }
    }

    fn send(&mut self, message: &str) {
        json::parse(message).unwrap_or_else(|e| panic!("{e}: {message}"));
        write!(self.to, "Content-Length: {}\r\n\r\n{message}", message.len()).unwrap();
        self.to.flush().unwrap();
    }

    fn read(&mut self) -> Json {
        let mut length = 0;
        loop {
            let mut line = String::new();
            assert_ne!(self.from.read_line(&mut line).unwrap(), 0, "the server has ended");
            match line.trim_end().strip_prefix("Content-Length: ") {
                Some(n) => length = n.parse().unwrap(),
                None => break,
            }
        }
        let mut body = vec![0; length];
        self.from.read_exact(&mut body).unwrap();
        json::parse(std::str::from_utf8(&body).unwrap()).unwrap()
    }

    /// The answer to a request, without the notifications before it.
    fn ask(&mut self, method: &str, params: &str) -> Json {
        self.send(&format!(r#"{{"jsonrpc":"2.0","id":7,"method":"{method}","params":{params}}}"#));
        loop {
            let message = self.read();
            if message.get("id").is_some() {
                assert_eq!(message.get("id").and_then(Json::as_u64), Some(7));
                return message;
            }
        }
    }

    /// The diagnostics after `text` is there.
    fn show(&mut self, method: &str, text: &str) -> String {
        let (uri, text) = (self.uri(), Json::String(text.to_owned()).dump());
        let what = match method {
            "didOpen" => {
                format!(r#""textDocument":{{"uri":"{uri}","languageId":"nix","version":1,"text":{text}}}"#)
            }
            _ => format!(
                r#""textDocument":{{"uri":"{uri}","version":2}},"contentChanges":[{{"text":{text}}}]"#
            ),
        };
        let method = format!("textDocument/{method}");
        self.send(&format!(r#"{{"jsonrpc":"2.0","method":"{method}","params":{{{what}}}}}"#));
        let shown = self.read();
        assert_eq!(shown.get("method").and_then(Json::as_str), Some("textDocument/publishDiagnostics"));
        shown.get("params").unwrap().get("diagnostics").unwrap().dump()
    }

    fn uri(&self) -> String {
        format!("file://{}/some%20dir/package.nix", self.dir.display())
    }

    fn at(&self, character: usize) -> String {
        let uri = self.uri();
        format!(r#"{{"textDocument":{{"uri":"{uri}"}},"position":{{"line":1,"character":{character}}}}}"#)
    }
}

impl Drop for Editor {
    fn drop(&mut self) {
        let _ = self.server.kill();
        let _ = self.server.wait();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn an_editor() {
    let mut e = Editor::start();
    let about = e.ask("initialize", r#"{"processId":null,"rootUri":null,"capabilities":{}}"#);
    let has = |key: &str| about.get("result").unwrap().get("capabilities").unwrap().get(key).is_some();
    assert!(has("hoverProvider") && has("completionProvider") && has("textDocumentSync"));
    e.send(r#"{"jsonrpc":"2.0","method":"initialized","params":{}}"#);

    // After an emoji, which is two units.
    let errors = e.show("didOpen", "{ tool, tolo }:\n[ \"\u{1f600}\" tool.versoin ]");
    for part in [
        "nixpkgs has no 'tolo'",
        r#""range":{"end":{"character":12,"line":0},"start":{"character":8,"line":0}}"#,
        "no attribute 'versoin'; did you mean 'version'?",
        r#""range":{"end":{"character":19,"line":1},"start":{"character":12,"line":1}}"#,
    ] {
        assert!(errors.contains(part), "no {part} in {errors}");
    }
    assert_eq!(e.show("didChange", "{ tool, pythonThings }:\n[ tool.version pythonThings.numpy ]"), "[]");
    let hover = e.ask("textDocument/hover", &e.at(8)).dump();
    assert!(hover.contains("String") && hover.contains(r#""start":{"character":7,"line":1}"#), "{hover}");

    e.show("didChange", "{ tool }:\n[ ./.. (let a = tool; in a) ]");
    let found = e.ask("textDocument/definition", &e.at(26)).get("result").unwrap().dump();
    assert!(found.contains(r#""start":{"character":12,"line":1}"#), "{found}");
    fs::write(e.dir.join("default.nix"), "").unwrap();
    fs::create_dir_all(e.dir.join("some dir")).unwrap();
    let found = e.ask("textDocument/definition", &e.at(4)).get("result").unwrap().dump();
    assert!(found.contains(&format!("file://{}/default.nix", e.dir.display())), "{found}");

    e.show("didChange", "{ tool }:\n[ tool.versoin ]");
    let uri = e.uri();
    let range = r#"{"start":{"line":1,"character":9},"end":{"line":1,"character":9}}"#;
    let params =
        format!(r#"{{"textDocument":{{"uri":"{uri}"}},"range":{range},"context":{{"diagnostics":[]}}}}"#);
    let actions = e.ask("textDocument/codeAction", &params).get("result").unwrap().dump();
    assert!(
        actions.contains(r#""newText":"version""#) && actions.contains("Change to 'version'"),
        "{actions}"
    );

    // While something is typed, and the file is not right.
    let errors = e.show("didChange", "{ tool, pythonThings }:\n{ a = pythonThings.\n  b = 1; }");
    assert!(errors.contains(r#""code":"syntax""#), "{errors}");
    let names = e.ask("textDocument/completion", &e.at(19)).get("result").unwrap().dump();
    assert_eq!(names, r#"{"isIncomplete":false,"items":[{"detail":"Any","label":"numpy"}]}"#);

    let unknown = e.ask("textDocument/rename", "{}");
    assert!(unknown.get("error").is_some());
    e.ask("shutdown", "null");
    e.send(r#"{"jsonrpc":"2.0","method":"exit"}"#);
    assert!(e.server.wait().unwrap().success());
}
