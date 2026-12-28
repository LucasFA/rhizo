//! Talks to `rhizo mcp` as an agent's client would.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

use rhizo_core::json::{self, Json};

struct Client {
    server: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
}

impl Client {
    fn start(options: &[&str]) -> Self {
        let mut server = Command::new(env!("CARGO_BIN_EXE_rhizo"))
            .arg("mcp")
            .args(options)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let (stdin, stdout) = (server.stdin.take(), BufReader::new(server.stdout.take().unwrap()));
        Self { server, stdin, stdout }
    }

    fn send(&mut self, message: &str) {
        writeln!(self.stdin.as_mut().unwrap(), "{message}").unwrap();
    }

    fn receive(&mut self) -> Json {
        let mut line = String::new();
        self.stdout.read_line(&mut line).unwrap();
        json::parse(&line).unwrap_or_else(|e| panic!("{e}: {line:?}"))
    }

    /// Sends a request, and returns the response to it.
    fn request(&mut self, id: u32, method: &str, params: &str) -> Json {
        self.send(&format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"{method}","params":{params}}}"#));
        let response = self.receive();
        assert_eq!(response.get("id").and_then(Json::as_u64), Some(id.into()), "{}", response.dump());
        response
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        // The server ends when its input does.
        self.stdin = None;
        let status = self.server.wait().unwrap();
        assert!(status.success() || std::thread::panicking());
    }
}

fn at<'a>(v: &'a Json, path: &[&str]) -> &'a Json {
    path.iter().fold(v, |v, k| v.get(k).unwrap_or_else(|| panic!("no {k} in {}", v.dump())))
}

/// The error code of a response, or the text and `isError` of its result.
fn outcome(response: &Json) -> Result<(String, bool), String> {
    if let Some(e) = response.get("error") {
        return Err(at(e, &["code"]).dump());
    }
    let text = at(&at(response, &["result", "content"]).as_array().unwrap()[0], &["text"]);
    Ok((text.as_str().unwrap().to_owned(), *at(response, &["result", "isError"]) == Json::Bool(true)))
}

#[test]
fn protocol() {
    let mut c = Client::start(&[]);
    // A version we know is agreed to; for another, we answer with ours.
    for (wanted, agreed) in [("2025-06-18", "2025-06-18"), ("1999-01-01", "2025-11-25")] {
        let params = format!(r#"{{"protocolVersion":"{wanted}","capabilities":{{}},"clientInfo":{{}}}}"#);
        let r = c.request(1, "initialize", &params);
        assert_eq!(at(&r, &["result", "protocolVersion"]).as_str(), Some(agreed));
    }
    c.send(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);

    // Every command with --json output is a tool.
    let r = c.request(2, "tools/list", "{}");
    let mut tools: Vec<String> = at(&r, &["result", "tools"])
        .as_array()
        .unwrap()
        .iter()
        .map(|t| at(t, &["name"]).as_str().unwrap().replace('_', " "))
        .collect();
    tools.sort();
    let schema = Command::new(env!("CARGO_BIN_EXE_rhizo")).arg("schema").output().unwrap();
    let schema = json::parse(&String::from_utf8(schema.stdout).unwrap()).unwrap();
    let commands: Vec<&String> = at(&schema, &["commands"]).as_object().unwrap().keys().collect();
    assert_eq!(tools.iter().collect::<Vec<_>>(), commands);

    let mut call = |params: &str| outcome(&c.request(3, "tools/call", params));
    let (text, failed) = call(r#"{"name":"nar_hash","arguments":{"paths":["/dev/null/x"]}}"#).unwrap();
    assert!(failed && text.contains("cli.input"), "{text}");
    let here = env!("CARGO_MANIFEST_DIR");
    let ok = format!(r#"{{"name":"nar_hash","arguments":{{"paths":["{here}/src","{here}/tests"]}}}}"#);
    let (text, failed) = call(&ok).unwrap();
    assert!(!failed && text.lines().count() == 2, "{text}");
    // Some lines of many.
    let mut part = |page: &str| {
        let (text, _) = call(&ok.replace("]}", &format!("],{page}}}"))).unwrap();
        text.lines().map(|l| json::parse(l).unwrap()).collect::<Vec<_>>()
    };
    let all = part(r#""limit":2"#);
    let some = part(r#""limit":1"#);
    let more = at(&some[1], &["more"]);
    assert!(some.len() == 2 && some[0] == all[0] && *at(more, &["last"]) == all[1], "{}", more.dump());
    assert_eq!([at(more, &["lines"]).as_u64(), at(more, &["offset"]).as_u64()], [Some(2), Some(1)]);
    assert_eq!(part(r#""offset":1"#), &all[1..]);
    assert!(part(r#""offset":7"#)[0].get("more").is_some());
    for bad in [
        r#"{"name":"nar_hash","arguments":{"paths":["/"],"limit":"1"}}"#,
        r#"{"name":"nonesuch","arguments":{}}"#,
        r#"{"name":"nar_hash"}"#,
        r#"{"name":"nar_hash","arguments":{"paths":[]}}"#,
        r#"{"name":"nar_hash","arguments":{"paths":"/"}}"#,
        r#"{"name":"nar_hash","arguments":{"paths":["/"],"extra":1}}"#,
        // An argument must not turn into an option.
        r#"{"name":"closure","arguments":{"installables":["--store-root=/"]}}"#,
        r#"{"name":"build","arguments":{"installables":["x"],"store-root":"/x","jobs":0}}"#,
    ] {
        assert_eq!(call(bad), Err("-32602".into()), "{bad}");
    }
    assert_eq!(outcome(&c.request(4, "nonesuch", "{}")), Err("-32601".into()));
    c.send("not json");
    assert_eq!(outcome(&c.receive()), Err("-32700".into()));
}

#[test]
fn callers_get_no_more_than_the_policy() {
    let names = |c: &mut Client| -> Vec<String> {
        let r = c.request(1, "tools/list", "{}");
        let tools = at(&r, &["result", "tools"]).as_array().unwrap();
        tools.iter().map(|t| at(t, &["name"]).as_str().unwrap().to_owned()).collect()
    };
    let mut c = Client::start(&["--read-only"]);
    let tools = names(&mut c);
    assert!(tools.contains(&"closure".into()));
    for name in ["build", "substitute", "index"] {
        assert!(!tools.contains(&name.into()));
        let call = format!(r#"{{"name":"{name}","arguments":{{"store-root":"/x"}}}}"#);
        assert_eq!(outcome(&c.request(2, "tools/call", &call)), Err("-32602".into()));
    }

    let root = std::env::temp_dir().join(format!("rhizo-mcp-policy-{}", std::process::id()));
    let mut c = Client::start(&[&format!("--store-root={}", root.display()), "--cache=file:///nonexistent"]);
    assert!(names(&mut c).contains(&"build".into()));
    let r = c.request(2, "tools/list", "{}");
    assert!(!r.dump().contains("store-root\":{"), "{}", r.dump());
    let path = "/nix/store/00000000000000000000000000000000-x";
    let call = |extra: &str| {
        format!(r#"{{"name":"substitute","arguments":{{"paths":["{path}"],"dry-run":true{extra}}}}}"#)
    };
    // The fixed cache is used: it doesn't have the path.
    let (text, failed) = outcome(&c.request(3, "tools/call", &call(""))).unwrap();
    assert!(failed && text.contains("cache.not-found"), "{text}");
    for extra in [r#","store-root":"/x""#, r#","cache":"https://example.org""#] {
        assert_eq!(outcome(&c.request(4, "tools/call", &call(extra))), Err("-32602".into()));
    }
}

#[test]
fn cancelling_a_build_stops_it() {
    if !Command::new("nix-instantiate").arg("--version").output().is_ok_and(|o| o.status.success()) {
        return eprintln!("skipping: nix not found");
    }
    if std::env::var_os("RHIZO_BWRAP").is_none() && Command::new("bwrap").arg("--version").output().is_err() {
        return eprintln!("skipping: bwrap not found");
    }
    let dir = std::env::temp_dir().join(format!("rhizo-mcp-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    // The builder's command line has this, to find the process by.
    let marker = format!("rhizo-mcp-test-{}", std::process::id());
    let expr = format!(
        r#"derivation {{ name = "{marker}"; system = builtins.currentSystem; builder = "/bin/sh";
             args = [ "-c" "while :; do :; done; echo {marker}" ]; }}"#
    );
    let drv = Command::new("nix-instantiate").args(["-E", &expr]).output().unwrap();
    let drv = String::from_utf8(drv.stdout).unwrap();
    let running = || {
        fs::read_dir("/proc").unwrap().flatten().any(|p| {
            let line = fs::read(p.path().join("cmdline")).unwrap_or_default();
            let line = String::from_utf8_lossy(&line).into_owned();
            line.contains("while :;") && line.contains(&marker)
        })
    };
    let wait_until = |state: bool| {
        let start = Instant::now();
        while running() != state {
            assert!(start.elapsed() < Duration::from_secs(30), "the builder's running is not {state}");
            std::thread::sleep(Duration::from_millis(50));
        }
    };

    let mut c = Client::start(&[]);
    c.send(
        &format!(
            r#"{{"jsonrpc":"2.0","id":"b","method":"tools/call","params":{{"name":"build","arguments":
           {{"installables":["{}"],"store-root":"{}","cache":"file:///nonexistent"}}}}}}"#,
            drv.trim(),
            dir.join("root").display()
        )
        .replace('\n', ""),
    );
    wait_until(true);
    // Other requests are answered meanwhile.
    c.request(1, "ping", "{}");
    c.send(r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":"b"}}"#);
    wait_until(false);
    // There is no response to a cancelled request: the next is to this one.
    c.request(2, "ping", "{}");
    drop(c);
    rhizo_core::nar::remove_tree(&dir).unwrap();
}
