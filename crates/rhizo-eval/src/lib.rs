//! An evaluator for the Nix language (OBJECTIVES.md M6). It gives the values
//! and derivations that Nix gives, which `tests/parity.rs` checks.
//!
//! It only reads: store paths are computed, nothing is written to the store
//! and nothing is built.

mod builtins;
mod code;
mod convert;
mod eval;
mod fetch;
mod flake;
mod lock;
mod print;
mod regex;
mod store;
mod toml;
mod value;

use code::{Code, Compiler, Scope, canonical};
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use value::{Env, Frame, FxMap};

pub use fetch::{Registries, Sources};
pub use flake::Source;
pub use lock::{Change, Relocked, Resolve, Resolved, Update, again, input_path};
pub use store::{Build, Realised};
pub use value::{Attr, Attrs, Closure, Ctx, CtxElem, Str, Sym, Value};

pub type R<T = Value> = Result<T, Box<Error>>;

/// A byte in one of the files read so far.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pos(u32);

impl Pos {
    pub const NONE: Pos = Pos(0);
}

#[derive(Debug, Clone)]
pub struct Error {
    /// Stable, for programs.
    pub code: &'static str,
    pub message: String,
    /// Where it happened, then what was being done, innermost first.
    pub trace: Vec<(Pos, String)>,
}

/// More would only repeat itself.
const MAX_TRACE: usize = 50;

impl Error {
    pub fn new(message: impl Into<String>) -> Box<Error> {
        Error::with_code("eval.error", message)
    }

    pub fn with_code(code: &'static str, message: impl Into<String>) -> Box<Error> {
        Box::new(Error { code, message: message.into(), trace: Vec::new() })
    }

    /// Something that Nix can do and this cannot yet.
    pub fn unsupported(what: impl std::fmt::Display) -> Box<Error> {
        Error::with_code("eval.unsupported", format!("{what} is not supported yet"))
    }

    pub fn at(mut self: Box<Self>, pos: Pos) -> Box<Self> {
        if self.trace.is_empty() && pos != Pos::NONE {
            self.trace.push((pos, String::new()));
        }
        self
    }

    pub fn during(mut self: Box<Self>, pos: Pos, what: impl FnOnce() -> String) -> Box<Self> {
        if self.trace.len() < MAX_TRACE {
            self.trace.push((pos, what()));
        }
        self
    }

    /// Whether `builtins.tryEval` catches it.
    pub fn is_catchable(&self) -> bool {
        matches!(self.code, "eval.throw" | "eval.assert")
    }
}

/// What the result depends on, besides the files.
#[derive(Clone)]
pub struct Options {
    /// `builtins.currentSystem`
    pub system: String,
    /// `builtins.nixPath`: prefixes (perhaps empty) and paths.
    pub nix_path: Vec<(String, String)>,
    /// As Nix's `--pure-eval`: no environment, time or system.
    pub pure: bool,
    /// Gets sources that aren't in the store. Without it, that is an error.
    pub fetch: Option<Arc<dyn Sources>>,
    /// Builds what is imported from derivations. Without it, only what was
    /// built before can be.
    pub build: Option<Build>,
}

impl Default for Options {
    fn default() -> Self {
        let os = if cfg!(target_os = "macos") { "darwin" } else { std::env::consts::OS };
        let path = std::env::var("NIX_PATH").unwrap_or_default();
        let entry = |e: &str| match e.split_once('=') {
            Some((prefix, path)) => (prefix.to_owned(), path.to_owned()),
            None => (String::new(), e.to_owned()),
        };
        Options {
            system: format!("{}-{os}", std::env::consts::ARCH),
            nix_path: path.split(':').filter(|e| !e.is_empty()).map(entry).collect(),
            pure: false,
            fetch: None,
            build: None,
        }
    }
}

struct File {
    start: u32,
    path: Rc<str>,
    src: Rc<str>,
}

pub struct Eval {
    options: Options,
    files: RefCell<Vec<File>>,
    imports: RefCell<HashMap<String, Value>>,
    globals: OnceCell<FxMap<Sym, Value>>,
    depth: Cell<u32>,
    names: eval::Names,
    store: store::Store,
    regexes: RefCell<builtins::Regexes>,
}

/// Runs `f` with an evaluator, in a thread with enough stack for programs
/// that recurse as deeply as Nix allows.
pub fn run<T: Send>(options: Options, f: impl FnOnce(&Eval) -> T + Send) -> T {
    const STACK: usize = 8 << 30;
    let work = move || {
        let eval = Eval {
            options,
            files: RefCell::default(),
            imports: RefCell::default(),
            globals: OnceCell::new(),
            depth: Cell::new(0),
            names: eval::Names::new(),
            store: store::Store::default(),
            regexes: RefCell::default(),
        };
        let result = f(&eval);
        // To free every value takes long, and the process ends soon.
        std::mem::forget(eval);
        result
    };
    std::thread::scope(|s| {
        let thread = std::thread::Builder::new().stack_size(STACK).spawn_scoped(s, work);
        match thread.expect("a thread can be started").join() {
            Ok(result) => result,
            Err(panic) => std::panic::resume_unwind(panic),
        }
    })
}

impl Eval {
    fn globals(&self) -> &FxMap<Sym, Value> {
        self.globals.get_or_init(|| builtins::globals(&self.options))
    }

    /// Evaluates source text, with paths relative to `dir`.
    pub fn eval_str(&self, src: &str, dir: &str) -> R {
        self.eval_source("«string»", src, dir, &None, None)
    }

    fn eval_own(&self, src: &str) -> R {
        self.eval_source("«rhizo»", src, "/", &None, None)
    }

    /// The value of a file, or of the `default.nix` in a directory.
    pub fn import(&self, path: &str) -> R {
        let path = self.source_file(path)?;
        if let Some(v) = self.imports.borrow().get(&path) {
            return self.force(v);
        }
        let v = self.eval_file(&path, &None, None)?;
        self.imports.borrow_mut().insert(path, v.clone());
        Ok(v)
    }

    /// As `import`, where the file also sees the attributes of `scope`.
    fn scoped_import(&self, scope: &Attrs, path: &str) -> R {
        let path = self.source_file(path)?;
        let frame = Frame::new(scope.len(), &None);
        let mut vars = FxMap::default();
        for (i, a) in scope.iter().enumerate() {
            vars.insert(a.name, i as u32);
            frame.set(i, a.value.clone());
        }
        self.eval_file(&path, &Some(frame), Some(&Scope::Vars(vars, None)))
    }

    fn eval_file(&self, path: &str, env: &Env, scope: Option<&Scope>) -> R {
        let src = self.read(path)?;
        let src = String::from_utf8(src).map_err(|_| Error::new(format!("{path} is not UTF-8")))?;
        let dir = path.rsplit_once('/').map_or("/", |(dir, _)| dir);
        self.eval_source(path, &src, dir, env, scope)
    }

    fn eval_source(&self, name: &str, src: &str, dir: &str, env: &Env, scope: Option<&Scope>) -> R {
        let start = {
            let mut files = self.files.borrow_mut();
            let start = files.last().map_or(1, |f| f.start as usize + f.src.len() + 1);
            // Positions are 32 bits.
            let start = u32::try_from(start + src.len()).map(|end| end - src.len() as u32);
            let start = start.map_err(|_| Error::new("more than 4 GiB of source files"))?;
            files.push(File { start, path: name.into(), src: src.into() });
            start
        };
        let file = rhizo_nix::parse(src).map_err(|e| {
            Error::with_code("eval.syntax", format!("syntax error: {}", e.message))
                .at(Pos(start + e.span.start))
        })?;
        let code = Compiler { eval: self, src, dir, start }.expr(&file.root, scope)?;
        // Closures refer to it for as long as they like.
        let code: &'static Code = Box::leak(Box::new(code));
        self.eval(code, env)
    }

    /// The result of a function for one argument.
    pub fn call_with(&self, f: &Value, arg: &Value) -> R {
        self.call(f.clone(), std::slice::from_ref(arg), Pos::NONE)
    }

    /// The value at a path of attributes, or `None` if there is none.
    pub fn select_path<S: AsRef<str>>(&self, v: &Value, path: &[S]) -> R<Option<Value>> {
        let mut v = self.force(v)?;
        for name in path {
            let next = match &v {
                Value::Attrs(set) => set.get(Sym::new(name.as_ref())).cloned(),
                _ => None,
            };
            let Some(next) = next else { return Ok(None) };
            v = self.force(&next)?;
        }
        Ok(Some(v))
    }

    /// Calls a function whose arguments all have defaults, as Nix does with
    /// what files and `--expr` give.
    pub fn auto_call(&self, v: &Value) -> R {
        match v {
            Value::Lambda(f) if f.code.formals.is_some() => self.call_with(v, &Value::set([])),
            v => Ok(v.clone()),
        }
    }

    /// The path of its `.drv` file, if it is a derivation.
    pub fn derivation_path(&self, v: &Value) -> R<Option<String>> {
        match self.force(v)? {
            Value::Attrs(set) if self.is_derivation(&set)? => {
                set.get(Sym::new("drvPath")).map(|path| self.to_text(path)).transpose()
            }
            _ => Ok(None),
        }
    }

    /// The strings in a list.
    pub fn strings<C: FromIterator<String>>(&self, v: &Value) -> R<C> {
        self.force_list(v)?.iter().map(|v| self.to_text(v)).collect()
    }

    pub fn to_json_text(&self, v: &Value) -> R<String> {
        Ok(self.to_json(v, &mut None)?.dump())
    }

    /// File, line and column.
    pub fn locate(&self, pos: Pos) -> Option<(Rc<str>, usize, usize)> {
        let files = self.files.borrow();
        let i = files.partition_point(|f| f.start <= pos.0).checked_sub(1)?;
        let (line, column) = rhizo_nix::position(&files[i].src, pos.0 - files[i].start);
        Some((files[i].path.clone(), line, column))
    }

    /// The message, and where it was.
    pub fn explain(&self, error: &Error) -> String {
        let mut out = error.message.clone();
        for (pos, what) in &error.trace {
            let place = self.locate(*pos).map(|(file, line, column)| format!("{file}:{line}:{column}"));
            out += "\n  ";
            out += &match (place, what.as_str()) {
                (Some(place), "") => format!("at {place}"),
                (Some(place), what) => format!("while {what}, at {place}"),
                (None, what) => format!("while {what}"),
            };
        }
        out
    }
}

/// `path` relative to `dir`, without `.` and `..`.
pub fn absolute(path: &str, dir: &str) -> String {
    if path.starts_with('/') { canonical(path) } else { canonical(&format!("{dir}/{path}")) }
}
