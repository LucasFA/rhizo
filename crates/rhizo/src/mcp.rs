//! `rhizo mcp`: a Model Context Protocol server on stdin and stdout, for
//! agents (objectives G2). Messages are JSON-RPC 2.0, one per line.
//!
//! Every tool is one rhizo command, run as a separate process with `--json`,
//! so tools and commands cannot differ. A result has the command's lines,
//! which `rhizo schema` describes, without the progress events. If there are
//! many, it has some of them and says how to get more.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{self, BufRead, Read};
use std::process::{Child, Command, ExitCode, Stdio};
use std::sync::{Arc, Mutex};

use rhizo_build::kill::kill_tree;
use rhizo_core::json::{self, Json};

/// Protocol versions that this server is known to follow, newest first.
/// They don't differ in anything used here.
const VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    /// A positional argument.
    Arg,
    /// Any number of positional arguments, but at least one.
    Args,
    /// `--name`
    Flag,
    /// `--name=value`
    Text,
    Count,
}
use Kind::*;

struct Param {
    /// For options, the name without `--`.
    name: &'static str,
    kind: Kind,
    required: bool,
    help: &'static str,
}

const fn param(name: &'static str, kind: Kind, required: bool, help: &'static str) -> Param {
    Param { name, kind, required, help }
}

const INSTALLABLE: &str =
    "A flake reference such as `nixpkgs#hello` or `nixpkgs#git^doc`, a .drv path, or a store path";
const FLAKE_OR_DRV: &str = "A flake reference such as `nixpkgs#hello`, or a .drv path";
const STORE_ROOT: Param =
    param("store-root", Text, false, "A directory with rhizo's own store, to look in first");
const INTO: Param =
    param("store-root", Text, true, "The directory to install into; paths go to <store-root>/nix/store");
const OFFLINE: Param = param("offline", Flag, false, "Don't ask the binary cache");
const CACHE: Param = param("cache", Text, false, "The binary cache's URL; default https://cache.nixos.org");
const KEY: Param = param("trusted-key", Text, false, "NAME:KEY of the public key to trust for that cache");
const SYSTEM: Param =
    param("system", Text, false, "Such as `x86_64-linux`; default is the machine's own system");
const PLAN: Param = param(
    "plan",
    Text,
    false,
    "The `id` of the plan from a dry run: do exactly that, or nothing if the plan has changed",
);
const PROFILE: Param =
    param("profile", Text, false, "The directory of another profile than the user's, ~/.local/share/rhizo");
const DRY_RUN: Param = param("dry-run", Flag, false, "Only return the plan, changing nothing");

struct Tool {
    /// The command, with `_` for spaces.
    name: &'static str,
    /// It only reads. (It may let Nix evaluate, which fills Nix's caches.)
    read_only: bool,
    help: &'static str,
    /// Positional parameters in the order of the command line.
    params: &'static [Param],
}

const TOOLS: &[Tool] = &[
    Tool {
        name: "lookup",
        read_only: true,
        help: "Find the store paths of a flake's packages, or which packages a store path comes from. \
               Instant, but needs `index` to have run once for the flake (error `index.missing`).",
        params: &[
            param("flake", Arg, true, "Such as `nixpkgs`"),
            param("queries", Args, true, "Attributes such as `python3Packages.numpy`, or store paths"),
            SYSTEM,
        ],
    },
    Tool {
        name: "search",
        read_only: true,
        help: "Find packages by words in their name, main program and description. \
               Instant, but needs `index` to have run once for the flake (error `index.missing`).",
        params: &[
            param("words", Args, true, "A package must have all of them"),
            param("flake", Text, false, "Default `nixpkgs`"),
            SYSTEM,
            param("most", Count, false, "How many packages; default 20"),
        ],
    },
    Tool {
        name: "index",
        read_only: false,
        help: "Evaluate all packages of a flake once, for `lookup` and `search`. Minutes for nixpkgs, and nothing if it \
               was done before. Only writes to rhizo's cache directory.",
        params: &[
            param("flake", Arg, false, "Default `nixpkgs`"),
            param(
                "files",
                Flag,
                false,
                "Also get the lists of files, for `provides`: minutes, and 57,000 requests to the cache",
            ),
            SYSTEM,
            param("jobs", Count, false, "Evaluations at a time; each can take 2 GiB of memory"),
            CACHE,
        ],
    },
    Tool {
        name: "provides",
        read_only: true,
        help: "Find the packages that have a program, library, header, pkg-config or CMake file, such as `rg`, \
               `libz.so`, `zlib.h` or `bin/ld`. Instant, but needs `index` to have run with `files` once \
               (error `index.missing`). Without the packages of large sets such as python3Packages.",
        params: &[
            param("files", Args, true, "Names, or ends of paths"),
            param("flake", Text, false, "Default `nixpkgs`"),
            SYSTEM,
            param("most", Count, false, "How many files; default 20"),
        ],
    },
    Tool {
        name: "closure",
        read_only: true,
        help: "List what a package needs at run time, with the size of each path and the size it adds \
               (what would go if it did). Nothing has to be installed.",
        params: &[
            param("installables", Args, true, INSTALLABLE),
            param("sort", Text, false, "`added` (default), `size` or `name`"),
            STORE_ROOT,
            OFFLINE,
            CACHE,
            KEY,
        ],
    },
    Tool {
        name: "why",
        read_only: true,
        help: "Explain why something is in a package's run-time closure: a shortest chain of references.",
        params: &[
            param("installable", Arg, true, INSTALLABLE),
            param("target", Arg, true, "A package name such as `openssl`, or a store path"),
            STORE_ROOT,
            OFFLINE,
            CACHE,
            KEY,
        ],
    },
    Tool {
        name: "diff",
        read_only: true,
        help: "Compare the run-time closures of two packages: added, removed and changed versions, sizes.",
        params: &[
            param("before", Arg, true, INSTALLABLE),
            param("after", Arg, true, INSTALLABLE),
            STORE_ROOT,
            OFFLINE,
            CACHE,
            KEY,
        ],
    },
    Tool {
        name: "sbom",
        read_only: true,
        help: "List what a package consists of at run time: each program and library with its version, \
               the addresses of its sources, its patches, and the CVEs those are named after. Nothing \
               has to be installed.",
        params: &[param("installables", Args, true, FLAKE_OR_DRV), STORE_ROOT, OFFLINE, CACHE, KEY],
    },
    Tool {
        name: "rebuilds",
        read_only: true,
        help: "List what has to be built again, to build some packages, if a dependency changes.",
        params: &[
            param("installables", Args, true, INSTALLABLE),
            param("target", Arg, true, "What changes: a package name such as `zlib`, or a store path"),
        ],
    },
    Tool {
        name: "check",
        read_only: true,
        help: "Find mistakes in Nix files without evaluating them: misspelt names, attributes and packages, \
               and values that don't fit the types in `#:` comments or what nixpkgs expects. An `error` is \
               surely wrong, a `hint` may be right. The first \
               check against a version of nixpkgs takes about 15 seconds longer.",
        params: &[
            param("files", Args, true, "Paths of .nix files"),
            param(
                "as",
                Text,
                false,
                "The type of files that don't declare one, such as `Package` for what callPackage takes",
            ),
            param(
                "nixpkgs",
                Text,
                false,
                "The flake to check names against; default: the nixpkgs that a file is in, or what the nearest \
                 `flake.lock` names, or `nixpkgs`",
            ),
        ],
    },
    Tool {
        name: "module_rdeps",
        read_only: true,
        help: "Find what would be affected if options of NixOS changed or went away: the modules and tests that set \
               or read them, or name them in a rename. Reads the files without evaluating them, so it doesn't \
               find names that are computed.",
        params: &[
            param("option", Arg, true, "Such as `services.redis`, which includes all options below it"),
            param("paths", Args, false, "Look only in these files and directories, not in nixpkgs"),
            param(
                "nixpkgs",
                Text,
                false,
                "The flake to look in; default: the nixpkgs around the current directory, or what the nearest \
                 `flake.lock` names, or `nixpkgs`",
            ),
        ],
    },
    Tool {
        name: "module_list",
        read_only: true,
        help: "List the modules of NixOS: their options, whether they have a maintainer, what uses and tests them, \
               and the errors that `check` finds in them. Without filters that is all of them, over 2,000; with \
               several, those that fit all. That nothing in NixOS uses a module is no proof: people may. \
               `check` misses some errors, such as a package that is gone but is named through \
               mkPackageOption.",
        params: &[
            param("unmaintained", Flag, false, "Only modules without a maintainer"),
            param(
                "untested",
                Flag,
                false,
                "Only modules whose options no test of NixOS sets or reads; leaves out those without options",
            ),
            param(
                "unused",
                Flag,
                false,
                "Only modules whose options no other module sets or reads, or only modules that fit these filters \
                 as well; leaves out those without options",
            ),
            param("errors", Flag, false, "Only modules with errors, of those that fit the other filters"),
            param(
                "hints",
                Flag,
                false,
                "Also give the hints of `check`, which may be right; `errors` then also means modules with hints",
            ),
            param(
                "nixpkgs",
                Text,
                false,
                "The flake to look in; default: the nixpkgs around the current directory, or what the nearest \
                 `flake.lock` names, or `nixpkgs`",
            ),
        ],
    },
    Tool {
        name: "eval",
        read_only: true,
        help: "Evaluate an attribute of a flake to JSON: a package's version, a list of names, a setting. \
               A derivation comes with its drvPath. Nothing is built, unless the evaluation itself imports \
               the result of a build; that goes to rhizo's cache.",
        params: &[
            param(
                "flake",
                Arg,
                true,
                "Such as `nixpkgs#hello.version`, or `.#packages` for the flake in the current directory",
            ),
            SYSTEM,
        ],
    },
    Tool {
        name: "flake_inputs",
        read_only: true,
        help: "List the locked inputs of a flake from its flake.lock, and inputs locked at several versions.",
        params: &[param("flake", Arg, true, "The flake's directory, or its flake.lock")],
    },
    Tool {
        name: "flake_follows",
        read_only: true,
        help: "List the inputs of inputs that aren't what the flakes that have them were locked with, because \
               of `follows` or another reference. If something of an input fails to build, one of these may \
               be why. Downloads the flakes to see their flake.lock.",
        params: &[param("flake", Arg, true, "The flake's directory, or its flake.lock")],
    },
    Tool {
        name: "flake_lock",
        read_only: false,
        help: "Bring the flake.lock of a flake on this computer up to date with its flake.nix, and list what \
               changed. Inputs that were locked before stay as they are, unless you update them. Use \
               check first to see what would change.",
        params: &[
            param("flake", Arg, true, "The flake's directory"),
            param("check", Flag, false, "Only return the changes, writing nothing"),
            param(
                "update",
                Text,
                false,
                "An input to lock again, such as `nixpkgs`, or `a/b` for one of a's",
            ),
            param("update-all", Flag, false, "Lock all inputs again"),
        ],
    },
    Tool {
        name: "clean",
        read_only: false,
        help: "Remove what was not used for some time from rhizo's own cache: sources, indexes and builds \
               that evaluations needed. All of it can be made again. Also what was installed but is no longer, \
               after which `undo` cannot bring it back. Store roots are not touched.",
        params: &[
            param("dry-run", Flag, false, "Only return what would be removed"),
            param("older-than", Count, false, "Days without use; default 30"),
            PROFILE,
        ],
    },
    Tool {
        name: "build",
        read_only: false,
        help: "Build packages into a store root: substitute what the cache has, and build the rest in a \
               sandbox. Use dry-run first to see the plan.",
        params: &[
            param("installables", Args, true, INSTALLABLE),
            INTO,
            DRY_RUN,
            PLAN,
            param("rebuild", Flag, false, "Build the packages even if cached, and compare with the cache"),
            param("jobs", Count, false, "Builds at a time"),
            CACHE,
            KEY,
        ],
    },
    Tool {
        name: "install",
        read_only: false,
        help: "Install packages for the user, or other versions of them. The programs are then in the profile's \
               `current/bin`. Use dry-run first to see the plan; `undo` takes it back.",
        params: &[
            param("installables", Args, true, INSTALLABLE),
            DRY_RUN,
            PLAN,
            param("jobs", Count, false, "Builds at a time"),
            PROFILE,
            CACHE,
            KEY,
        ],
    },
    Tool {
        name: "upgrade",
        read_only: false,
        help: "Install what the flakes of installed packages have now. Use dry-run first to see the plan and \
               which versions change; `undo` takes it back.",
        params: &[
            param("names", Args, false, "The packages' names, from `installed`; default is all"),
            DRY_RUN,
            PLAN,
            param("jobs", Count, false, "Builds at a time"),
            PROFILE,
            CACHE,
            KEY,
        ],
    },
    Tool {
        name: "remove",
        read_only: false,
        help: "Uninstall packages of the user. `undo` takes it back.",
        params: &[param("names", Args, true, "The packages' names, from `installed`"), PROFILE],
    },
    Tool {
        name: "undo",
        read_only: false,
        help: "Take back the last `install` or `remove`, or go to another generation.",
        params: &[
            param("to", Text, false, "The number of a generation, from `installed` with `all`"),
            PROFILE,
        ],
    },
    Tool {
        name: "installed",
        read_only: true,
        help: "List what is installed for the user, and with `all` also every earlier state.",
        params: &[param("all", Flag, false, "Every generation, not only the current one"), PROFILE],
    },
    Tool {
        name: "substitute",
        read_only: false,
        help: "Download store paths and their closures into a store root. Use dry-run first to see the plan.",
        params: &[param("paths", Args, true, "Store paths"), INTO, DRY_RUN, PLAN, CACHE, KEY],
    },
    Tool {
        name: "drv_add",
        read_only: false,
        help: "Write derivations to a store root, for `build` with the same store root. Each is given as \
               a JSON file in the format of `nix derivation show` (one derivation, version 4). Leave \
               output paths out of `outputs`, and empty in `env`, to have them computed.",
        params: &[param("files", Args, true, "Paths of JSON files"), INTO, DRY_RUN],
    },
    Tool {
        name: "drv_check",
        read_only: true,
        help: "Check that rhizo computes the same paths for .drv files as Nix did.",
        params: &[
            param("drvs", Args, true, "Paths of .drv files"),
            param("closure", Flag, false, "Also check everything they are built from"),
        ],
    },
    Tool {
        name: "nar_hash",
        read_only: true,
        help: "Compute the NAR hash (as in narHash) and NAR size of files or directories.",
        params: &[param("paths", Args, true, "Paths")],
    },
];

pub fn string(s: &str) -> Json {
    Json::String(s.to_owned())
}

/// What every tool has, about the part of a long result that is wanted.
const PAGE: [Param; 2] = [
    param("limit", Count, false, "Return at most this many lines; default 200, and fewer if they are long"),
    param("offset", Count, false, "Leave out this many lines first"),
];
const LINES: usize = 200;
/// About 15,000 tokens.
const BYTES: usize = 50_000;

/// The lines that are asked for. If there are more after them, or none, the
/// last one says so, and has what the last of all is: a summary or an error.
fn page(lines: &[Json], limit: Option<u64>, offset: Option<u64>) -> String {
    let number = |n: Option<u64>| n.map(|n| usize::try_from(n).unwrap_or(usize::MAX));
    let start = number(offset).unwrap_or(0).min(lines.len());
    let mut out = String::new();
    let mut next = start;
    for line in lines[start..].iter().take(number(limit).unwrap_or(LINES)) {
        let line = line.dump();
        if next > start && out.len() + line.len() > BYTES {
            break;
        }
        out += &line;
        out.push('\n');
        next += 1;
    }
    if next < lines.len() || start == lines.len() {
        let number = |n: usize| Json::Number(n.to_string());
        let last = lines.last().cloned().unwrap_or(Json::Null);
        let more = [("lines", number(lines.len())), ("offset", number(next)), ("last", last)];
        out += &object([("more", object(more))]).dump();
    }
    out.trim_end().to_owned()
}

pub fn object<const N: usize>(entries: [(&str, Json); N]) -> Json {
    Json::Object(entries.into_iter().map(|(k, v)| (k.to_owned(), v)).collect())
}

/// What whoever starts the server allows its callers.
pub struct Policy {
    /// Only offer the tools that are `read_only`.
    pub read_only: bool,
    /// Options with a value that callers can neither change nor see, for
    /// each tool that has them.
    pub fixed: Vec<(&'static str, String)>,
}

impl Policy {
    /// The options that can be fixed.
    pub const OPTIONS: [&'static str; 4] = ["store-root", "profile", "cache", "trusted-key"];

    fn tools(&self) -> impl Iterator<Item = &'static Tool> {
        TOOLS.iter().filter(|t| t.read_only || !self.read_only)
    }

    /// The parameters of `tool` that are left to the caller.
    fn params(&self, tool: &'static Tool) -> impl Iterator<Item = &'static Param> {
        tool.params.iter().filter(|p| self.fixed.iter().all(|(name, _)| *name != p.name))
    }
}

impl Tool {
    fn describe(&'static self, policy: &Policy) -> Json {
        let mut properties = BTreeMap::new();
        for p in policy.params(self).chain(&PAGE) {
            let mut schema = BTreeMap::from([("description".to_owned(), string(p.help))]);
            let kind = match p.kind {
                Arg | Text => "string",
                Flag => "boolean",
                Count => "integer",
                Args => "array",
            };
            schema.insert("type".to_owned(), string(kind));
            if p.kind == Args {
                schema.insert("items".to_owned(), object([("type", string("string"))]));
                schema.insert("minItems".to_owned(), Json::Number("1".into()));
            }
            if p.kind == Count {
                let least = if p.name == "offset" { "0" } else { "1" };
                schema.insert("minimum".to_owned(), Json::Number(least.into()));
            }
            properties.insert(p.name.to_owned(), Json::Object(schema));
        }
        let required = policy.params(self).filter(|p| p.required).map(|p| string(p.name)).collect();
        object([
            ("name", string(self.name)),
            ("description", string(self.help)),
            (
                "inputSchema",
                object([
                    ("type", string("object")),
                    ("properties", Json::Object(properties)),
                    ("required", Json::Array(required)),
                    ("additionalProperties", Json::Bool(false)),
                ]),
            ),
            (
                "annotations",
                object([
                    ("readOnlyHint", Json::Bool(self.read_only)),
                    // Paths are added; nothing that exists is changed.
                    ("destructiveHint", Json::Bool(false)),
                    ("idempotentHint", Json::Bool(self.name != "undo")),
                ]),
            ),
        ])
    }

    /// The command line for a call.
    fn command_line(
        &'static self,
        policy: &Policy,
        arguments: &BTreeMap<String, Json>,
    ) -> Result<Vec<String>, String> {
        let known = |name: &str| policy.params(self).chain(&PAGE).any(|p| p.name == name);
        if let Some(name) = arguments.keys().find(|k| !known(k)) {
            return Err(format!("{} has no parameter {name:?}", self.name));
        }
        for p in &PAGE {
            if arguments.get(p.name).is_some_and(|v| *v != Json::Null && v.as_u64().is_none()) {
                return Err(format!("{}: {:?} must be a number", self.name, p.name));
            }
        }
        let mut line: Vec<String> = self.name.split('_').map(str::to_owned).collect();
        line.push("--json".into());
        for (name, value) in &policy.fixed {
            if self.params.iter().any(|p| p.name == *name) {
                line.push(format!("--{name}={value}"));
            }
        }
        for p in policy.params(self) {
            let wrong = |what: &str| format!("{}: {:?} must be {what}", self.name, p.name);
            let Some(v) = arguments.get(p.name).filter(|v| **v != Json::Null) else {
                if p.required {
                    return Err(format!("{} needs {:?}", self.name, p.name));
                }
                continue;
            };
            // What looks like an option must not become one.
            let positional = |v: &Json| match v.as_str() {
                Some(s) if s.starts_with("--") => Err(wrong("something that doesn't start with --")),
                Some(s) if !s.is_empty() => Ok(s.to_owned()),
                _ => Err(wrong("a string that isn't empty")),
            };
            match p.kind {
                Arg => line.push(positional(v)?),
                Args => {
                    let list = v.as_array().filter(|v| !v.is_empty());
                    for v in list.ok_or_else(|| wrong("a list that isn't empty"))? {
                        line.push(positional(v)?);
                    }
                }
                Flag => match v {
                    Json::Bool(true) => line.push(format!("--{}", p.name)),
                    Json::Bool(false) => {}
                    _ => return Err(wrong("true or false")),
                },
                Text => {
                    let s = v.as_str().ok_or_else(|| wrong("a string"))?;
                    line.push(format!("--{}={s}", p.name));
                }
                Count => {
                    let n = v.as_u64().filter(|n| *n > 0).ok_or_else(|| wrong("a positive integer"))?;
                    line.push(format!("--{}={n}", p.name));
                }
            }
        }
        Ok(line)
    }
}

/// Calls in progress, by request ID: their processes, to be able to cancel.
#[derive(Default)]
struct Calls {
    running: HashMap<String, Arc<Mutex<Child>>>,
    cancelled: HashSet<String>,
}

fn send(message: Json) {
    outln!("{}", message.dump());
}

fn respond(id: &Json, result: Json) {
    send(object([("jsonrpc", string("2.0")), ("id", id.clone()), ("result", result)]));
}

fn respond_error(id: &Json, code: i32, message: &str) {
    let error = object([("code", Json::Number(code.to_string())), ("message", string(message))]);
    send(object([("jsonrpc", string("2.0")), ("id", id.clone()), ("error", error)]));
}

/// Runs a command, and responds unless the call gets cancelled.
fn call(id: &Json, line: &[String], page: [Option<u64>; 2], calls: &Mutex<Calls>) -> io::Result<()> {
    let mut child = Command::new(std::env::current_exe()?)
        .args(line)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let (mut out, mut err) = (child.stdout.take().expect("piped"), child.stderr.take().expect("piped"));
    let (key, child) = (id.dump(), Arc::new(Mutex::new(child)));
    let lock = || calls.lock().expect("no panics while locked");
    lock().running.insert(key.clone(), Arc::clone(&child));
    let (mut text, mut messages) = (Vec::new(), Vec::new());
    std::thread::scope(|s| {
        s.spawn(|| err.read_to_end(&mut messages));
        out.read_to_end(&mut text)
    })?;
    let status = child.lock().expect("no panics while locked").wait()?;
    let mut calls = lock();
    calls.running.remove(&key);
    if calls.cancelled.remove(&key) {
        return Ok(());
    }
    drop(calls);

    let mut lines = Vec::new();
    for line in String::from_utf8_lossy(&text).lines() {
        match json::parse(line) {
            Ok(v) if v.get("event").is_some() => {}
            Ok(v) => lines.push(v),
            Err(e) => return Err(io::Error::other(format!("unexpected output: {e}"))),
        }
    }
    if lines.is_empty() {
        return Err(io::Error::other(String::from_utf8_lossy(&messages).trim().to_owned()));
    }
    // Exit code 1 without an error is an answer: `why` found no chain.
    let failed = !status.success() && lines.last().is_some_and(|l| l.get("error").is_some());
    let text = self::page(&lines, page[0], page[1]);
    let content = object([("type", string("text")), ("text", string(&text))]);
    respond(id, object([("content", Json::Array(vec![content])), ("isError", Json::Bool(failed))]));
    Ok(())
}

pub fn serve(policy: &Policy) -> Result<ExitCode, String> {
    let calls = Mutex::new(Calls::default());
    let calls = &calls;
    std::thread::scope(|threads| {
        for line in io::stdin().lock().lines() {
            let line = line.map_err(|e| format!("cannot read stdin: {e}"))?;
            if line.trim().is_empty() {
                continue;
            }
            let Ok(message) = json::parse(&line) else {
                respond_error(&Json::Null, -32700, "not valid JSON");
                continue;
            };
            let params = message.get("params");
            let param = |k: &str| params.and_then(|p| p.get(k));
            let method = message.get("method").and_then(Json::as_str);
            let Some(id) = message.get("id") else {
                // A notification. Only cancelling matters here.
                if let (Some("notifications/cancelled"), Some(id)) = (method, param("requestId")) {
                    let mut calls = calls.lock().expect("no panics while locked");
                    if let Some(child) = calls.running.get(&id.dump()).cloned() {
                        calls.cancelled.insert(id.dump());
                        // While it is locked and running, nobody else waits
                        // for it, so its process ID is not reused.
                        let mut child = child.lock().expect("no panics while locked");
                        if matches!(child.try_wait(), Ok(None)) {
                            kill_tree(child.id());
                        }
                    }
                }
                continue;
            };
            match method {
                Some("initialize") => {
                    let wanted = param("protocolVersion").and_then(Json::as_str);
                    let version = VERSIONS.into_iter().find(|v| Some(*v) == wanted).unwrap_or(VERSIONS[0]);
                    let server =
                        object([("name", string("rhizo")), ("version", string(env!("CARGO_PKG_VERSION")))]);
                    respond(
                        id,
                        object([
                            ("protocolVersion", string(version)),
                            ("capabilities", object([("tools", object([]))])),
                            ("serverInfo", server),
                            (
                                "instructions",
                                string(
                                    "Queries about Nix packages, and builds into a separate store. Results \
                                     are the lines of `rhizo <command> --json`; errors have a stable code. A \
                                     long result ends with a line `more`: how many `lines` there are, the \
                                     `last` one, and the `offset` to call the tool with again for the rest.",
                                ),
                            ),
                        ]),
                    );
                }
                Some("ping") => respond(id, object([])),
                Some("tools/list") => respond(
                    id,
                    object([("tools", Json::Array(policy.tools().map(|t| t.describe(policy)).collect()))]),
                ),
                Some("tools/call") => {
                    let name = param("name").and_then(Json::as_str).unwrap_or("");
                    let Some(tool) = policy.tools().find(|t| t.name == name) else {
                        respond_error(id, -32602, &format!("there is no tool {name:?}"));
                        continue;
                    };
                    let none = BTreeMap::new();
                    let arguments = param("arguments").and_then(Json::as_object).unwrap_or(&none);
                    match tool.command_line(policy, arguments) {
                        Err(why) => respond_error(id, -32602, &why),
                        Ok(line) => {
                            let id = id.clone();
                            let page = ["limit", "offset"].map(|k| arguments.get(k).and_then(Json::as_u64));
                            threads.spawn(move || {
                                if let Err(e) = call(&id, &line, page, calls) {
                                    respond_error(&id, -32603, &format!("rhizo {}: {e}", line.join(" ")));
                                }
                            });
                        }
                    }
                }
                _ => respond_error(id, -32601, "there is no such method"),
            }
        }
        Ok(ExitCode::SUCCESS)
    })
}
