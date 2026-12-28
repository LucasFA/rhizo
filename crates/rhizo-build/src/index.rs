//! The output-path index: every package attribute of one locked flake (one
//! nixpkgs revision) with the store paths of its outputs. After the one
//! evaluation that builds it, attributes map to store paths, and store paths
//! back to attributes, without evaluating anything (objectives D3, G7).
//!
//! Evaluating all of nixpkgs at once takes more memory than most computers
//! have, and an evaluator frees little of it while it runs. So it is done in
//! chunks of attributes, each by a [`Worker`] that should be a process of its
//! own. A set of packages, such as `python3Packages`, answers with its names,
//! which then are chunks of their own.
//!
//! An index file is text: a JSON header line, then one line per attribute,
//! `attr <tab> about <tab> outputs to install <tab> out=<base name> <tab>
//! dev=…`, where `about` has the fields of [`About`] with U+001F between them.
//! An attribute that nixpkgs refuses to evaluate (unfree, broken, insecure)
//! only has those two; one whose evaluation failed has `!` and the message.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc;

use rhizo_core::StorePath;
use rhizo_core::json::{self, Json};
use rhizo_eval::{Error, Options, Value};

use crate::BuildError;
use crate::clean::mark_used;
use crate::host::DEFAULT_OUTPUTS;
use crate::installable::{self, Pinned};

/// Bumped when the file format or the meaning of an entry changes.
const FORMAT: u64 = 4;

/// How many attributes to evaluate at once. More would share more work, but
/// take more memory.
const CHUNK: usize = 1000;

/// More attributes than this failing outright (not merely refusing) means
/// that something else is wrong, such as a full disk.
const MAX_FAILURES: usize = 100;

/// The flake's packages for a system: what the attribute path in
/// `flake#attr` is looked up in. `packages` comes before `legacyPackages`.
const PACKAGES: &str = "f: s: (f.legacyPackages.${s} or { }) // (f.packages.${s} or { })";

/// What is at an attribute path. For a set of packages, its names. For a
/// package, what [`About`] says, the outputs `nix build` would install and every
/// output's path; a build needs `drvPath`, so a package without one has no
/// usable outputs either.
///
/// It enters the sets that Nix enters (`recurseForDerivations = true`). At the
/// top level, sets marked with an explicit `false` are entered too:
/// `python3Packages` is marked so only because `python314Packages` is the same
/// set. Copies of the whole package set (`pkgsStatic`, `buildPackages`) are
/// not: they have most of its names. Attributes that throw are left out: they
/// are removed packages and platform restrictions, with nothing to look up.
const AT: &str = r#"defaultOutputs: pkgs: let
  names = s: builtins.length (builtins.attrNames s);
  copy = v: 2 * names (builtins.intersectAttrs v pkgs) > names pkgs;
  kind = top: v: if !builtins.isAttrs v then "" else
    if v.type or null == "derivation" then "drv" else
    if v.recurseForDerivations or false == true then "set" else
    if top && v.recurseForDerivations or null == false && !copy v then "set" else "";
  about = d: map
    (v: let r = builtins.tryEval v; in if r.success && builtins.isString r.value then r.value else "")
    [ (d.pname or d.name) (d.version or "") (d.meta.mainProgram or "") (d.meta.description or "") ];
  package = d: builtins.seq d.drvPath {
    install = defaultOutputs d;
    outputs = builtins.listToAttrs
      (map (o: { name = o; value = d.${o}.outPath; }) (d.outputs or [ "out" ]));
  };
in path: let
  v = builtins.foldl' (s: n: s.${n}) pkgs path;
  r = builtins.tryEval (kind (builtins.length path == 1) v);
  p = builtins.tryEval (let p = package v; in builtins.deepSeq p p);
in if path == [ ] || r.success && r.value == "set" then builtins.attrNames v
  else if r.success && r.value == "drv" then { about = about v; package = if p.success then p.value else null; }
  else false"#;

pub type AttrPath = Vec<String>;

/// Splits `python3Packages."foo.bar"` as Nix does: at dots outside quotes.
pub fn parse_attr(s: &str) -> Option<AttrPath> {
    let mut path = vec![String::new()];
    let mut quoted = false;
    for c in s.chars() {
        match c {
            '"' => quoted = !quoted,
            '.' if !quoted => path.push(String::new()),
            c => path.last_mut().expect("never empty").push(c),
        }
    }
    (!quoted && path.iter().all(|n| !n.is_empty())).then_some(path)
}

/// The inverse of [`parse_attr`].
pub fn show_attr(path: &[String]) -> String {
    let names: Vec<String> =
        path.iter().map(|n| if n.contains('.') { format!("\"{n}\"") } else { n.clone() }).collect();
    names.join(".")
}

/// What a package says about itself, if it does.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct About {
    /// Without the version.
    pub name: String,
    pub version: String,
    /// The command that `nix run` runs.
    pub program: String,
    pub description: String,
}

impl About {
    fn from_json(v: &Json) -> Option<About> {
        let clean = |s: &str| {
            s.chars().map(|c| if c.is_control() { ' ' } else { c }).collect::<String>().trim().into()
        };
        let mut all = v.as_array()?.iter().map(|v| v.as_str().map(clean));
        let mut next = || all.next()?;
        Some(About { name: next()?, version: next()?, program: next()?, description: next()? })
    }

    fn write(&self, out: &mut String) {
        let fields = [&*self.name, &self.version, &self.program, &self.description];
        out.push_str(&fields.join("\x1f"));
    }

    fn parse(text: &str) -> About {
        let mut all = text.split('\x1f').map(str::to_owned);
        let mut next = || all.next().unwrap_or_default();
        About { name: next(), version: next(), program: next(), description: next() }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    Package {
        /// The outputs that stand for the package when none are named.
        install: BTreeSet<String>,
        outputs: BTreeMap<String, StorePath>,
    },
    /// Evaluation throws: the package is unfree, broken, insecure, …
    Refused,
    /// Evaluation fails in a way Nix code cannot catch.
    Failed(String),
}

impl Entry {
    fn from_json(v: &Json) -> Option<Entry> {
        if *v == Json::Null {
            return Some(Entry::Refused);
        }
        let install = v
            .get("install")?
            .as_array()?
            .iter()
            .map(|o| o.as_str().map(str::to_owned))
            .collect::<Option<_>>()?;
        let mut outputs = BTreeMap::new();
        for (name, path) in v.get("outputs")?.as_object()? {
            match StorePath::parse(path.as_str()?) {
                Ok(p) => outputs.insert(name.clone(), p),
                // A placeholder: the output is content-addressed.
                Err(_) => {
                    return Some(Entry::Failed(format!(
                        "the path of output {name} is known only after building"
                    )));
                }
            };
        }
        Some(Entry::Package { install, outputs })
    }

    fn write(&self, attr: &str, about: &About, out: &mut String) {
        out.push_str(attr);
        out.push('\t');
        about.write(out);
        match self {
            Entry::Refused => {}
            Entry::Failed(why) => {
                out.push_str("\t!");
                out.extend(why.chars().map(|c| if c.is_control() { ' ' } else { c }));
            }
            Entry::Package { install, outputs } => {
                let install: Vec<&str> = install.iter().map(String::as_str).collect();
                let _ = write!(out, "\t{}", install.join(","));
                for (name, path) in outputs {
                    let _ = write!(out, "\t{name}={}", path.base_name());
                }
            }
        }
        out.push('\n');
    }

    /// Parses what follows the attribute and what is said about it.
    fn parse(rest: Option<&str>) -> Option<Entry> {
        let Some(rest) = rest else { return Some(Entry::Refused) };
        if let Some(why) = rest.strip_prefix('!') {
            return Some(Entry::Failed(why.to_owned()));
        }
        let mut fields = rest.split('\t');
        let install = fields.next()?.split(',').map(str::to_owned).collect();
        let outputs = fields
            .map(|f| {
                let (name, base) = f.split_once('=')?;
                Some((name.to_owned(), StorePath::from_base_name(base).ok()?))
            })
            .collect::<Option<_>>()?;
        Some(Entry::Package { install, outputs })
    }
}

/// What is at an attribute path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Found {
    Package(Entry, About),
    /// More names.
    Set(Vec<String>),
    Nothing,
}

impl Found {
    fn from_json(v: &Json) -> Option<Found> {
        match v {
            Json::Bool(false) => Some(Found::Nothing),
            Json::Array(names) => {
                names.iter().map(|n| n.as_str().map(str::to_owned)).collect::<Option<_>>().map(Found::Set)
            }
            Json::Null => Some(Found::Package(Entry::Refused, About::default())),
            Json::String(why) => Some(Found::Package(Entry::Failed(why.clone()), About::default())),
            v => {
                Some(Found::Package(Entry::from_json(v.get("package")?)?, About::from_json(v.get("about")?)?))
            }
        }
    }
}

/// Progress: of `attrs` attributes, `done` are evaluated. Sets of packages
/// have more, which are counted when they are found.
pub struct Progress {
    pub done: usize,
    pub attrs: usize,
}

/// One worker per CPU, as far as memory goes: a chunk of nixpkgs takes up to
/// 2 GiB.
pub fn default_jobs() -> usize {
    let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
    let available_kib = fs::read_to_string("/proc/meminfo").ok().and_then(|m| {
        let line = m.lines().find_map(|l| l.strip_prefix("MemAvailable:"))?;
        line.trim().strip_suffix(" kB")?.parse::<usize>().ok()
    });
    available_kib.map_or(1, |k| cpus.min(k / (5 << 19))).max(1)
}

/// Something to evaluate about the packages of a flake.
#[derive(Debug, Clone, Copy)]
pub enum Ask<'a> {
    /// What a function, given as text, makes of all of them.
    Apply(&'a str),
    /// What is at each of these.
    At(&'a [AttrPath]),
}

/// Has [`answer`] answer, in another process.
pub type Worker<'a> = &'a (dyn Fn(Ask) -> Result<Json, BuildError> + Sync);

/// Evaluates in this process. The memory for it stays in use.
pub fn answer(flake: &Pinned, system: &str, ask: Ask) -> Result<Json, BuildError> {
    let options = Options { pure: true, fetch: installable::fetcher(), ..Options::default() };
    rhizo_eval::run(options, |eval| {
        let call = |f: &str, v: &Value| eval.call_with(&eval.eval_str(&format!("({f})"), "/")?, v);
        let failed = |e: Box<Error>| BuildError::Eval { code: e.code, message: eval.explain(&e) };
        let json = |v: &Value| json::parse(&eval.to_json_text(v)?).map_err(Error::new);
        let packages = flake.value(eval).and_then(|flake| {
            let packages = call(PACKAGES, &flake)?;
            eval.call_with(&packages, &Value::str(system))
        });
        let packages = packages.map_err(failed)?;
        let attrs = match ask {
            Ask::Apply(function) => return call(function, &packages).and_then(|v| json(&v)).map_err(failed),
            Ask::At(attrs) => attrs,
        };
        let at = call(&format!("({AT}) {DEFAULT_OUTPUTS}"), &packages).map_err(failed)?;
        let entry = |path: &AttrPath| {
            let path = path.iter().map(Value::str).collect();
            match eval.call_with(&at, &Value::list(path)).and_then(|v| json(&v)) {
                Ok(v) => v,
                Err(e) if matches!(e.code, "eval.throw" | "eval.assert") => Json::Null,
                Err(e) => Json::String(e.message),
            }
        };
        Ok(Json::Array(attrs.iter().map(entry).collect()))
    })
}

/// What is at each of `attrs`.
pub fn evaluate(worker: Worker, attrs: &[AttrPath]) -> Result<Vec<Found>, BuildError> {
    let answer = worker(Ask::At(attrs))?;
    let found: Option<Vec<Found>> = answer.as_array().and_then(|v| v.iter().map(Found::from_json).collect());
    let found = found.filter(|found| found.len() == attrs.len());
    found.ok_or_else(|| BuildError::Host("unexpected answer for a chunk".into()))
}

/// Everything below the empty path, with `jobs` workers at a time.
fn evaluate_all(
    jobs: usize,
    worker: Worker,
    mut on_progress: impl FnMut(Progress),
) -> Result<BTreeMap<AttrPath, (Entry, About)>, BuildError> {
    // Names that `flake#attr` cannot express.
    let usable = |n: &String| !n.is_empty() && !n.contains(|c: char| c == '"' || c.is_control());
    let mut entries = BTreeMap::new();
    // Neighbours stay together: they share most of their evaluation.
    let mut todo = VecDeque::from([AttrPath::new()]);
    let (mut running, mut failed, mut progress) = (0, 0, Progress { done: 0, attrs: 0 });
    std::thread::scope(|s| {
        let (tx, rx) = mpsc::channel();
        loop {
            while running < jobs.max(1) && !todo.is_empty() {
                let chunk: Vec<AttrPath> = todo.drain(..CHUNK.min(todo.len())).collect();
                let tx = tx.clone();
                s.spawn(move || tx.send(evaluate(worker, &chunk).map(|found| (chunk, found))));
                running += 1;
            }
            if running == 0 {
                return Ok(entries);
            }
            let (chunk, found) = rx.recv().expect("this thread has a sender too")?;
            running -= 1;
            for (path, found) in chunk.into_iter().zip(found) {
                progress.done += usize::from(!path.is_empty());
                match found {
                    Found::Nothing => {}
                    Found::Set(names) => {
                        let before = todo.len();
                        todo.extend(
                            names.into_iter().filter(usable).map(|n| [path.as_slice(), &[n]].concat()),
                        );
                        progress.attrs += todo.len() - before;
                    }
                    Found::Package(entry, about) => {
                        if let Entry::Failed(why) = &entry {
                            failed += 1;
                            if failed > MAX_FAILURES {
                                let attr = show_attr(&path);
                                return Err(BuildError::Host(format!(
                                    "more than {MAX_FAILURES} attributes fail to evaluate; one is {attr}: {why}"
                                )));
                            }
                        }
                        entries.insert(path, (entry, about));
                    }
                }
            }
            on_progress(Progress { ..progress });
        }
    })
}

pub struct Index {
    pub url: String,
    pub rev: Option<String>,
    pub system: String,
    /// The lines after the header.
    body: String,
}

/// Counts by kind of [`Entry`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Counts {
    pub packages: usize,
    pub refused: usize,
    pub failed: usize,
}

impl Index {
    /// Evaluates every package of `flake`, with `jobs` workers at a time.
    pub fn build(
        flake: &Pinned,
        system: &str,
        jobs: usize,
        worker: Worker,
        on_progress: impl FnMut(Progress),
    ) -> Result<Index, BuildError> {
        let mut body = String::new();
        for (path, (entry, about)) in evaluate_all(jobs, worker, on_progress)? {
            entry.write(&show_attr(&path), &about, &mut body);
        }
        Ok(Index { url: flake.url(), rev: flake.rev(), system: system.to_owned(), body })
    }

    /// Writes the index in one step, so that readers never see half of it.
    pub fn save(&self, file: &Path) -> Result<(), BuildError> {
        let string = |s: &str| Json::String(s.to_owned());
        let mut header = BTreeMap::from([
            ("format".to_owned(), Json::Number(FORMAT.to_string())),
            ("url".to_owned(), string(&self.url)),
            ("system".to_owned(), string(&self.system)),
        ]);
        if let Some(rev) = &self.rev {
            header.insert("rev".to_owned(), string(rev));
        }
        fs::create_dir_all(file.parent().unwrap_or(Path::new(".")))?;
        let tmp = file.with_extension(format!("tmp{}", std::process::id()));
        fs::write(&tmp, format!("{}\n{}", Json::Object(header).dump(), self.body))?;
        Ok(fs::rename(&tmp, file)?)
    }

    /// Reads an index file: `None` if there is none, or it has another format.
    pub fn load(file: &Path) -> Result<Option<Index>, BuildError> {
        let mut text = match fs::read_to_string(file) {
            Ok(t) => t,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let Some(end) = text.find('\n') else { return Ok(None) };
        let body = text.split_off(end + 1);
        let Ok(header) = json::parse(&text) else { return Ok(None) };
        let field = |k: &str| header.get(k).and_then(Json::as_str).map(str::to_owned);
        match (header.get("format").and_then(Json::as_u64), field("url"), field("system")) {
            (Some(FORMAT), Some(url), Some(system)) => {
                mark_used(file);
                Ok(Some(Index { url, rev: field("rev"), system, body }))
            }
            _ => Ok(None),
        }
    }

    /// Every attribute with its entry, sorted as Nix sorts attribute sets.
    pub fn entries(&self) -> impl Iterator<Item = (&str, Entry)> {
        self.body.lines().filter_map(|l| {
            let (attr, _, rest) = split_line(l);
            Some((attr, Entry::parse(rest)?))
        })
    }

    /// The packages that have all of `words` in what they say about themselves
    /// or in their attribute, best ones first, each with all attributes that
    /// are the same package.
    pub fn search(&self, words: &[&str]) -> Vec<Match> {
        let words: Vec<String> = words.iter().map(|w| w.to_lowercase()).collect();
        let mut found: Vec<Match> = Vec::new();
        let mut known = HashMap::new();
        for (attr, text, rest) in self.body.lines().map(split_line) {
            let lower = |s: &str| s.to_lowercase();
            let about = About::parse(text);
            let last = attr.rsplit('.').next().unwrap_or(attr).trim_matches('"');
            let texts = [last, &about.name, &about.program, &about.description, attr].map(lower);
            let Some(score) = words.iter().map(|w| score(w, &texts)).sum::<Option<u32>>() else { continue };
            // Those refused are the same if they say the same.
            if let Some(i) = known.get(&(text, rest)) {
                let same: &mut Match = &mut found[*i];
                same.score = same.score.max(score);
                same.attrs.push(attr.to_owned());
                continue;
            }
            known.insert((text, rest), found.len());
            let Some(entry) = Entry::parse(rest) else { continue };
            found.push(Match { attrs: vec![attr.to_owned()], score, about, entry });
        }
        for m in &mut found {
            m.attrs.sort_by_key(|a| (a.matches('.').count(), a.len()));
        }
        // Among equals, packages at the top, and then short names.
        found.sort_by_cached_key(|m| {
            let attr = &m.attrs[0];
            (std::cmp::Reverse(m.score), attr.matches('.').count(), attr.len(), attr.clone())
        });
        found
    }

    pub fn get(&self, attr: &[String]) -> Option<Entry> {
        let attr = show_attr(attr);
        let (_, _, rest) = self.body.lines().map(split_line).find(|(a, ..)| *a == attr)?;
        Entry::parse(rest)
    }

    /// The attributes that have `path` as an output, with the output's name.
    pub fn providers(&self, path: &StorePath) -> Vec<(&str, &str)> {
        self.attrs_of(&[&*path.base_name()].into()).into_values().next().unwrap_or_default()
    }

    /// [`providers`](Self::providers) of several paths, by their base names.
    pub fn attrs_of(&self, paths: &HashSet<&str>) -> HashMap<&str, Vec<(&str, &str)>> {
        let mut found: HashMap<&str, Vec<_>> = HashMap::new();
        for (attr, _, rest) in self.body.lines().map(split_line) {
            for field in rest.into_iter().flat_map(|r| r.split('\t').skip(1)) {
                if let Some((name, b)) = field.split_once('=') {
                    if paths.contains(b) {
                        found.entry(b).or_default().push((attr, name));
                    }
                }
            }
        }
        found
    }

    pub fn counts(&self) -> Counts {
        let mut c = Counts::default();
        for (_, _, rest) in self.body.lines().map(split_line) {
            match rest {
                None => c.refused += 1,
                Some(r) if r.starts_with('!') => c.failed += 1,
                Some(_) => c.packages += 1,
            }
        }
        c
    }
}

/// The attribute, what is said about it, and its [`Entry`].
fn split_line(l: &str) -> (&str, &str, Option<&str>) {
    let mut parts = l.splitn(3, '\t');
    let mut next = || parts.next();
    (next().unwrap_or_default(), next().unwrap_or_default(), next())
}

/// A package that was searched for.
#[derive(Debug)]
pub struct Match {
    /// The best one first.
    pub attrs: Vec<String>,
    score: u32,
    pub about: About,
    pub entry: Entry,
}

/// How well a word fits: in the name, the package's own name, its main
/// program, its description, or its whole attribute path.
fn score(word: &str, [name, package, program, description, attr]: &[String; 5]) -> Option<u32> {
    let names = [name, package, program];
    let words =
        |text: &str, fits: &dyn Fn(&str) -> bool| text.split(|c: char| !c.is_alphanumeric()).any(fits);
    let whole = |text: &str| words(text, &|w| w == word);
    // Not in the middle: `rg` is in `large`.
    let starts = |text: &str| words(text, &|w| w.starts_with(word));
    Some(match () {
        _ if names.contains(&&word.to_owned()) => 100,
        _ if names.iter().any(|n| whole(n)) => 40,
        _ if names.iter().any(|n| n.starts_with(word)) => 30,
        _ if names.iter().any(|n| n.contains(word)) => 20,
        _ if whole(description) => 15,
        _ if starts(description) => 5,
        _ if starts(attr) => 1,
        _ => return None,
    })
}

/// Where indexes are kept: `~/.cache/rhizo/index`.
pub fn directory() -> Result<PathBuf, BuildError> {
    crate::cache_dir("index")
}

/// The index file for a flake in `dir`.
pub fn file(dir: &Path, flake: &Pinned, system: &str) -> PathBuf {
    dir.join(format!("{}-{system}.tsv", flake.fingerprint()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn attr(s: &str) -> AttrPath {
        parse_attr(s).unwrap()
    }

    #[test]
    fn attribute_paths() {
        assert_eq!(attr("a.b-c"), ["a", "b-c"]);
        assert_eq!(attr(r#"a."b.c".d"#), ["a", "b.c", "d"]);
        for s in ["hello", r#"a."b.c".d"#, "python3Packages.numpy"] {
            assert_eq!(show_attr(&attr(s)), s);
        }
        for bad in ["", "a.", ".a", "a..b", "a.\"b"] {
            assert_eq!(parse_attr(bad), None, "{bad}");
        }
    }

    #[test]
    fn content_addressed_outputs_have_no_path() {
        let answer = r#"{"install":["out"],"outputs":{"out":"/1rz4g4znpzjwh1xymhjpm42vipw92pr73vdgl6xs1hycac8kf2n9"}}"#;
        let entry = Entry::from_json(&json::parse(answer).unwrap());
        assert!(matches!(entry, Some(Entry::Failed(why)) if why.contains("after building")));
        assert_eq!(Entry::from_json(&json::parse("{}").unwrap()), None);
    }

    #[test]
    fn lines_roundtrip() {
        let base = |n: &str| StorePath::from_base_name(&format!("{}-{n}", "0".repeat(32))).unwrap();
        let entries = [
            Entry::Refused,
            Entry::Failed("no\tsuch thing".into()),
            Entry::Package {
                install: ["bin".to_owned(), "man".to_owned()].into(),
                outputs: [("bin".to_owned(), base("x-bin")), ("man".to_owned(), base("x-man"))].into(),
            },
        ];
        let mut body = String::new();
        let about =
            About::from_json(&json::parse(r#"["x","1","","An\tx "]"#).unwrap()).expect("four strings");
        entries.iter().enumerate().for_each(|(i, e)| e.write(&format!("p{i}"), &about, &mut body));
        let index = Index { url: String::new(), rev: None, system: String::new(), body };
        assert_eq!(index.get(&attr("p0")), Some(Entry::Refused));
        assert_eq!(index.get(&attr("p1")), Some(Entry::Failed("no such thing".into())));
        assert_eq!(index.get(&attr("p2")).as_ref(), Some(&entries[2]));
        assert_eq!(index.get(&attr("p")), None);
        assert_eq!(index.providers(&base("x-man")), [("p2", "man")]);
        assert_eq!(index.counts(), Counts { packages: 1, refused: 1, failed: 1 });
        let found = index.search(&["p2", "AN"]);
        assert_eq!((found.len(), &*found[0].attrs[0], &*found[0].about.description), (1, "p2", "An x"));
    }

    #[test]
    fn best_matches_first() {
        let line = |attr: &str, about: &str| format!("{attr}\t{}\n", about.replace('|', "\x1f"));
        let body = [
            line("ripgrep-all", "ripgrep-all|1|rga|Ripgrep, but also in PDFs"),
            line("ripgrep", "ripgrep|15|rg|Recursively searches directories for a pattern"),
            line("python3Packages.numpy", "numpy|2||Scientific tools for Python"),
            line("python314Packages.numpy", "numpy|2||Scientific tools for Python"),
            line("vimPlugins.rg", "rg|1||A plugin"),
            line("big", "big|1||A large program"),
        ];
        let index = Index { url: String::new(), rev: None, system: String::new(), body: body.concat() };
        let search = |words: &[&str]| -> Vec<Vec<String>> {
            index.search(words).into_iter().map(|m| m.attrs).collect()
        };
        assert_eq!(search(&["rg"]), [["ripgrep"], ["vimPlugins.rg"], ["ripgrep-all"]]);
        assert_eq!(search(&["ripgrep"]), [["ripgrep"], ["ripgrep-all"]]);
        assert_eq!(search(&["python", "tool"]), [["python3Packages.numpy", "python314Packages.numpy"]]);
        assert_eq!(search(&["numpy", "pdf"]), [[""; 0]; 0]);
    }
}
