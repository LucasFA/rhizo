//! `rhizo lsp`: a language server, so that editors show what `rhizo check`
//! finds, the types of names, and the names that could be somewhere.

use std::collections::BTreeMap;
use std::io::{self, BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::rc::Rc;
use std::sync::mpsc::{self, Receiver, TryRecvError};

use rhizo_core::flake_ref;
use rhizo_core::json::{self, Json};
use rhizo_nix::{Definition, Diagnostic, Prelude, Probe, Session, Span};

use crate::check;
use crate::mcp::{object, string};
use crate::{Opts, USAGE};

/// An editor asks again when more is typed.
const MOST_NAMES: usize = 200;

/// `rhizo lsp [--nixpkgs=FLAKE]`
pub fn run(o: &Opts) -> Result<ExitCode, String> {
    if let Some(a) = o.args.first() {
        return Err(format!("lsp: unexpected argument {a:?}\n\n{USAGE}"));
    }
    let nixpkgs = o.value("--nixpkgs").map(str::to_owned);
    let (send, messages) = mpsc::channel();
    // Reading goes on during a check, which is not worth much if the file has
    // changed again.
    std::thread::spawn(move || {
        let mut stdin = io::stdin().lock();
        while let Ok(Some(message)) = read(&mut stdin) {
            if send.send(message).is_err() {
                break;
            }
        }
    });
    let serve =
        move || Server { nixpkgs, preludes: BTreeMap::new(), files: BTreeMap::new() }.serve(&messages);
    let thread = std::thread::Builder::new().stack_size(crate::threads::STACK).spawn(serve);
    let thread = thread.map_err(|e| format!("cannot start a thread: {e}"))?;
    Ok(thread.join().expect("the language server panicked"))
}

fn read(from: &mut impl BufRead) -> io::Result<Option<Json>> {
    let mut length = 0;
    loop {
        let mut line = String::new();
        if from.read_line(&mut line)? == 0 {
            return Ok(None);
        }
        let Some((name, value)) = line.trim_end().split_once(':') else { break };
        if name.eq_ignore_ascii_case("content-length") {
            length = value.trim().parse().map_err(io::Error::other)?;
        }
    }
    let mut body = String::new();
    from.take(length).read_to_string(&mut body)?;
    Ok(Some(json::parse(&body).unwrap_or(Json::Null)))
}

fn send(message: Json) {
    let body = message.dump();
    let mut out = io::stdout().lock();
    // Without an editor there is nobody to tell.
    let _ = write!(out, "Content-Length: {}\r\n\r\n{body}", body.len()).and_then(|()| out.flush());
}

struct File {
    text: String,
    /// Not checked since it changed.
    changed: bool,
}

struct Server {
    /// For all files, if it was given.
    nixpkgs: Option<String>,
    /// By the nixpkgs that they are for, made when they are needed.
    preludes: BTreeMap<String, Rc<Prelude>>,
    /// Those that are open, by their URI.
    files: BTreeMap<String, File>,
}

impl Server {
    fn serve(&mut self, messages: &Receiver<Json>) -> ExitCode {
        let mut is_ending = false;
        loop {
            let message = match messages.try_recv() {
                Ok(message) => message,
                Err(TryRecvError::Disconnected) => return ExitCode::from(1),
                Err(TryRecvError::Empty) => {
                    self.check_changed();
                    let Ok(message) = messages.recv() else { return ExitCode::from(1) };
                    message
                }
            };
            let method = message.get("method").and_then(Json::as_str).unwrap_or_default();
            let params = message.get("params").unwrap_or(&Json::Null);
            if method == "exit" {
                return ExitCode::from(if is_ending { 0 } else { 1 });
            }
            is_ending |= method == "shutdown";
            let Some(id) = message.get("id") else {
                self.note(method, params);
                continue;
            };
            let result = match method {
                "initialize" => Some(capabilities()),
                "shutdown" => Some(Json::Null),
                "textDocument/hover" => Some(self.hover(params).unwrap_or(Json::Null)),
                "textDocument/definition" => Some(self.definition(params).unwrap_or(Json::Null)),
                "textDocument/codeAction" => Some(self.actions(params).unwrap_or(Json::Null)),
                "textDocument/completion" => Some(self.complete(params).unwrap_or(Json::Null)),
                _ => None,
            };
            let answer = match result {
                Some(result) => ("result", result),
                None => {
                    let message = string(&format!("rhizo has no {method}"));
                    ("error", object([("code", Json::Number("-32601".into())), ("message", message)]))
                }
            };
            send(object([("jsonrpc", string("2.0")), ("id", id.clone()), answer]));
        }
    }

    fn note(&mut self, method: &str, params: &Json) {
        let document = params.get("textDocument");
        let text = |v: Option<&Json>, key: &str| v?.get(key)?.as_str().map(str::to_owned);
        let Some(uri) = text(document, "uri") else { return };
        let new = match method {
            "textDocument/didOpen" => text(document, "text"),
            // Always the whole file, as `capabilities` says.
            "textDocument/didChange" => {
                text(params.get("contentChanges").and_then(|c| c.as_array()?.last()), "text")
            }
            // Others may import it.
            "textDocument/didSave" => {
                self.files.values_mut().for_each(|file| file.changed = true);
                None
            }
            "textDocument/didClose" => {
                self.files.remove(&uri);
                publish(&uri, Vec::new());
                None
            }
            _ => None,
        };
        if let Some(text) = new {
            self.files.insert(uri, File { text, changed: true });
        }
    }

    /// Files on the disk can have changed, so a session isn't kept.
    fn session(&mut self, file: &Path) -> Session {
        let nixpkgs = match &self.nixpkgs {
            Some(flake) => flake.clone(),
            // A lock file that is being written may be wrong for a moment.
            None => check::nixpkgs_for(file).unwrap_or_else(|_| "nixpkgs".into()),
        };
        let prelude = self.preludes.entry(nixpkgs).or_insert_with_key(|nixpkgs| {
            let names = check::names(nixpkgs).map_err(|e| {
                let text = format!("rhizo can't find out what {nixpkgs} has: {e}");
                let params = object([("type", Json::Number("1".into())), ("message", string(&text))]);
                notify("window/showMessage", params);
            });
            Rc::new(Prelude::new(names.ok().as_ref()))
        });
        Session::new(prelude.clone())
    }

    fn check_changed(&mut self) {
        let mut files = std::mem::take(&mut self.files);
        for (uri, file) in files.iter_mut().filter(|(_, file)| file.changed) {
            file.changed = false;
            let path = path(uri);
            // Only a wrong type for the file would be an error.
            let found = check::find(&file.text, &path, &self.session(&path), None).unwrap_or_default();
            publish(uri, found.iter().map(|d| diagnostic(&file.text, d)).collect());
        }
        self.files = files;
    }

    fn probe(&mut self, uri: &str, src: &str, at: usize) -> Option<Probe> {
        let path = path(uri);
        let parsed = rhizo_nix::parse(src).ok()?;
        let expected = check::usual(&path, &parsed);
        self.session(&path).probe(&parsed, src, Some(&path), expected, u32::try_from(at).ok()?).ok()
    }

    fn hover(&mut self, params: &Json) -> Option<Json> {
        let (uri, text, at) = self.place(params)?;
        let (span, ty) = self.probe(&uri, &text, at)?.found?;
        let value = string(&format!("```\n{ty}\n```"));
        let contents = object([("kind", string("markdown")), ("value", value)]);
        Some(object([("contents", contents), ("range", range(&text, span))]))
    }

    fn definition(&self, params: &Json) -> Option<Json> {
        let (uri, text, at) = self.place(params)?;
        let parsed = rhizo_nix::parse(&text).ok()?;
        let (uri, range) = match rhizo_nix::definition(&parsed, u32::try_from(at).ok()?)? {
            Definition::Here(span) => (uri, range(&text, span)),
            Definition::Path(p) => {
                let mut file = path(&uri).parent()?.join(&*p).canonicalize().ok()?;
                if file.is_dir() {
                    file.push("default.nix");
                }
                (format!("file://{}", flake_ref::encode(file.to_str()?, "/")), range("", Span::default()))
            }
        };
        Some(object([("uri", string(&uri)), ("range", range)]))
    }

    fn actions(&mut self, params: &Json) -> Option<Json> {
        let uri = params.get("textDocument")?.get("uri")?.as_str()?;
        let (path, text) = (path(uri), self.files.get(uri)?.text.clone());
        let place = |which: &str| place(&text, params.get("range")?.get(which)?);
        let (start, end) = (place("start")?, place("end")?);
        let found = check::find(&text, &path, &self.session(&path), None).ok()?;
        let near = found.iter().filter(|d| d.start as usize <= end && start <= d.end as usize);
        let action = |d: &Diagnostic| {
            let new = d.fix.as_ref()?;
            let range = range(&text, Span { start: d.start, end: d.end });
            let edit = object([("range", range), ("newText", string(new))]);
            let changes = Json::Object(BTreeMap::from([(uri.to_owned(), Json::Array(vec![edit]))]));
            Some(object([
                ("title", string(&format!("Change to '{new}'"))),
                ("kind", string("quickfix")),
                ("diagnostics", Json::Array(vec![diagnostic(&text, d)])),
                ("edit", object([("changes", changes)])),
            ]))
        };
        Some(Json::Array(near.filter_map(action).collect()))
    }

    fn complete(&mut self, params: &Json) -> Option<Json> {
        let (uri, text, at) = self.place(params)?;
        let (before, after) = text.split_at(at);
        let start = before.rfind(|c: char| !c.is_ascii_alphanumeric() && !"_-'".contains(c));
        let typed = &before[start.map_or(0, |i| i + 1)..];
        // A name that isn't finished is often not enough for the parser.
        let name = if typed.is_empty() { "x" } else { "" };
        let probe = ["", ";", " = null;"].iter().find_map(|end| {
            let probe = self.probe(&uri, &format!("{before}{name}{end}{after}"), at)?;
            (!probe.names.is_empty()).then_some(probe)
        })?;
        let mut names = probe.names.iter().filter(|(name, _)| name.starts_with(typed));
        let item = |(name, ty): (&Rc<str>, &rhizo_nix::types::Type)| {
            object([("label", string(name)), ("detail", string(&ty.to_string()))])
        };
        let items = names.by_ref().take(MOST_NAMES).map(item).collect();
        let is_incomplete = Json::Bool(names.next().is_some());
        Some(object([("isIncomplete", is_incomplete), ("items", Json::Array(items))]))
    }

    /// The file and the byte that a request is about.
    fn place(&self, params: &Json) -> Option<(String, String, usize)> {
        let uri = params.get("textDocument")?.get("uri")?.as_str()?;
        let text = &self.files.get(uri)?.text;
        Some((uri.to_owned(), text.clone(), place(text, params.get("position")?)?))
    }
}

fn capabilities() -> Json {
    let sync = object([
        ("openClose", Json::Bool(true)),
        ("change", Json::Number("1".into())),
        ("save", Json::Bool(true)),
    ]);
    let completion = object([("triggerCharacters", Json::Array(vec![string(".")]))]);
    let all = [
        ("textDocumentSync", sync),
        ("hoverProvider", Json::Bool(true)),
        ("definitionProvider", Json::Bool(true)),
        ("codeActionProvider", Json::Bool(true)),
        ("completionProvider", completion),
    ];
    let about = object([("name", string("rhizo")), ("version", string(env!("CARGO_PKG_VERSION")))]);
    object([("capabilities", object(all)), ("serverInfo", about)])
}

fn notify(method: &str, params: Json) {
    send(object([("jsonrpc", string("2.0")), ("method", string(method)), ("params", params)]));
}

fn publish(uri: &str, found: Vec<Json>) {
    let params = object([("uri", string(uri)), ("diagnostics", Json::Array(found))]);
    notify("textDocument/publishDiagnostics", params);
}

fn diagnostic(src: &str, d: &Diagnostic) -> Json {
    object([
        ("range", range(src, Span { start: d.start, end: d.end })),
        // An error, or a warning: editors hardly show what they call a hint.
        ("severity", Json::Number(if d.hint { "2" } else { "1" }.into())),
        ("source", string("rhizo")),
        ("code", string(d.code)),
        ("message", string(&d.message)),
    ])
}

fn path(uri: &str) -> PathBuf {
    let path = uri.strip_prefix("file://").map(flake_ref::decode);
    // A file that isn't saved is nowhere.
    path.map_or_else(|| Path::new("/untitled").join("untitled.nix"), PathBuf::from)
}

fn range(src: &str, span: Span) -> Json {
    object([("start", position(src, span.start)), ("end", position(src, span.end))])
}

/// Lines from 0, and in them UTF-16 units.
fn position(src: &str, at: u32) -> Json {
    let before = &src[..(at as usize).min(src.len())];
    let line = before.rfind('\n').map_or(0, |i| i + 1);
    let number = |n: usize| Json::Number(n.to_string());
    let character = before[line..].encode_utf16().count();
    object([("line", number(before.matches('\n').count())), ("character", number(character))])
}

fn place(src: &str, position: &Json) -> Option<usize> {
    let number = |key: &str| usize::try_from(position.get(key)?.as_u64()?).ok();
    Some(byte(src, number("line")?, number("character")?))
}

fn byte(src: &str, line: usize, character: usize) -> usize {
    let start = match line {
        0 => 0,
        line => src.match_indices('\n').nth(line - 1).map_or(src.len(), |(i, _)| i + 1),
    };
    let mut left = character;
    for (i, c) in src[start..].char_indices() {
        if left == 0 || c == '\n' {
            return start + i;
        }
        left = left.saturating_sub(c.len_utf16());
    }
    src.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn positions() {
        let src = "a\n\u{1f600}é b\n";
        for (at, line, character) in [(0, 0, 0), (1, 0, 1), (2, 1, 0), (6, 1, 2), (8, 1, 3), (11, 2, 0)] {
            let shown = position(src, at).dump();
            assert_eq!(shown, format!(r#"{{"character":{character},"line":{line}}}"#));
            assert_eq!(byte(src, line, character), at as usize);
        }
        assert_eq!(byte(src, 0, 50), 1);
        assert_eq!(byte(src, 9, 0), src.len());
    }
}
