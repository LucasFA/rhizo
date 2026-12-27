//! The output-path index: every package attribute of one locked flake (one
//! nixpkgs revision) with the store paths of its outputs. After the one
//! evaluation that builds it, attributes map to store paths, and store paths
//! back to attributes, without evaluating anything (objectives D3, G7).
//!
//! Evaluation is delegated ([`host`]). A single `nix` process evaluating all
//! of nixpkgs needs more than 15 GiB, so the attributes are listed first and
//! then evaluated in chunks by a few processes.
//!
//! An index file is text: a JSON header line, then one line per attribute,
//! `attr <tab> outputs to install <tab> out=<base name> <tab> dev=…`. An
//! attribute that nixpkgs refuses to evaluate (unfree, broken, insecure) is
//! alone on its line; one whose evaluation failed has `!` and the message.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, mpsc};

use rhizo_core::StorePath;
use rhizo_core::json::{self, Json};

use crate::BuildError;
use crate::host::{self, Eval, LockedFlake};

/// Bumped when the file format or the meaning of an entry changes.
const FORMAT: u64 = 2;

/// Limits for one evaluation. The byte limit is for the attribute names,
/// which are passed in one argument, and Linux allows 128 KiB for that.
const CHUNK_ATTRS: usize = 2000;
const CHUNK_BYTES: usize = 64 * 1024;

/// More attributes than this failing outright (not merely refusing) means
/// that something else is wrong, such as a full disk.
const MAX_FAILURES: usize = 100;

/// The flake's packages for a system: what the attribute path in
/// `flake#attr` is looked up in. `packages` comes before `legacyPackages`.
const PACKAGES: &str = "f: s: (f.legacyPackages.${s} or { }) // (f.packages.${s} or { })";

/// Attribute paths of derivations, entering the sets Nix enters
/// (`recurseForDerivations = true`). At the top level, sets marked with an
/// explicit `false` are entered too: `python3Packages` is marked so only
/// because `python314Packages` is the same set. Copies of the whole package
/// set (`pkgsStatic`, `buildPackages`) are not: they have most of its names.
/// Attributes that throw are left out: they are removed packages and platform
/// restrictions, with nothing to look up.
const LIST: &str = r#"pkgs: let
  names = s: builtins.length (builtins.attrNames s);
  copy = v: 2 * names (builtins.intersectAttrs v pkgs) > names pkgs;
  kind = top: v: if !builtins.isAttrs v then "" else
    if v.type or null == "derivation" then "drv" else
    if v.recurseForDerivations or false == true then "set" else
    if top && v.recurseForDerivations or null == false && !copy v then "set" else "";
  go = prefix: set: builtins.concatMap (n: let
      path = prefix ++ [ n ];
      r = builtins.tryEval (kind (prefix == [ ]) set.${n});
    in if !r.success || r.value == "" then [ ] else if r.value == "drv" then [ path ] else go path set.${n})
    (builtins.attrNames set);
in go [ ] pkgs"#;

/// For each attribute path, the outputs `nix build` would install and every
/// output's path, or null if evaluating them throws. A build needs `drvPath`,
/// so a package without one has no usable outputs either.
const OUTPUTS: &str = r#"pkgs: map (path: let
    d = builtins.foldl' (s: n: s.${n}) pkgs path;
    v = {
      install = d.meta.outputsToInstall or [ (d.outputName or "out") ];
      outputs = builtins.listToAttrs
        (map (o: { name = o; value = d.${o}.outPath; }) (d.outputs or [ "out" ]));
    };
    r = builtins.tryEval (builtins.deepSeq [ d.drvPath v ] v);
  in if r.success then r.value else null)"#;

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

fn nix_string(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\"").replace('$', "\\$"))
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

    fn write(&self, attr: &str, out: &mut String) {
        out.push_str(attr);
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

    /// Parses what follows the attribute on its line.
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

pub enum Event {
    /// The attributes are listed; evaluating them comes next.
    Listed {
        attrs: usize,
    },
    Evaluated {
        done: usize,
        attrs: usize,
    },
}

/// One process per CPU, as far as memory goes: a chunk of nixpkgs takes up
/// to 1.5 GiB.
pub fn default_jobs() -> usize {
    let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
    let available_kib = fs::read_to_string("/proc/meminfo").ok().and_then(|m| {
        let line = m.lines().find_map(|l| l.strip_prefix("MemAvailable:"))?;
        line.trim().strip_suffix(" kB")?.parse::<usize>().ok()
    });
    available_kib.map_or(1, |k| cpus.min(k / (2 * 1024 * 1024))).max(1)
}

fn on_packages(flake: &LockedFlake, system: &str, function: &str) -> String {
    let (url, system) = (nix_string(&flake.url), nix_string(system));
    format!("({function}) (({PACKAGES}) (builtins.getFlake {url}) {system})")
}

fn list(flake: &LockedFlake, system: &str) -> Result<Vec<AttrPath>, BuildError> {
    let answer = match host::eval(&on_packages(flake, system, LIST))? {
        Eval::Value(v) => v,
        Eval::Failed(why) => return Err(BuildError::Host(format!("listing {}: {why}", flake.url))),
    };
    let paths: Option<Vec<AttrPath>> = answer.as_array().and_then(|v| {
        v.iter().map(|p| p.as_array()?.iter().map(|n| n.as_str().map(str::to_owned)).collect()).collect()
    });
    let mut paths = paths.ok_or_else(|| BuildError::Host("nix eval: unexpected attribute list".into()))?;
    // Names that `flake#attr` cannot express.
    paths.retain(|p| p.iter().all(|n| !n.is_empty() && !n.contains(|c: char| c == '"' || c.is_control())));
    Ok(paths)
}

/// Evaluates `attrs` in one process. If something in there fails outright,
/// which `tryEval` doesn't catch, halves the chunk until it is found.
pub fn evaluate(flake: &LockedFlake, system: &str, attrs: &[AttrPath]) -> Result<Vec<Entry>, BuildError> {
    let mut entries = Vec::new();
    evaluate_into(flake, system, attrs, &AtomicUsize::new(0), &mut entries)?;
    Ok(entries)
}

fn evaluate_into(
    flake: &LockedFlake,
    system: &str,
    attrs: &[AttrPath],
    failures: &AtomicUsize,
    entries: &mut Vec<Entry>,
) -> Result<(), BuildError> {
    if attrs.is_empty() {
        return Ok(());
    }
    let mut expr = on_packages(flake, system, OUTPUTS);
    expr.push_str(" [");
    for a in attrs {
        expr.push_str(" [");
        a.iter().for_each(|n| expr.push_str(&nix_string(n)));
        expr.push(']');
    }
    expr.push_str(" ]");
    match host::eval(&expr)? {
        Eval::Value(v) => {
            let got: Option<Vec<Entry>> = v.as_array().and_then(|v| v.iter().map(Entry::from_json).collect());
            match got {
                Some(got) if got.len() == attrs.len() => entries.extend(got),
                _ => return Err(BuildError::Host("nix eval: unexpected answer for a chunk".into())),
            }
        }
        Eval::Failed(why) if attrs.len() == 1 => {
            if failures.fetch_add(1, Ordering::Relaxed) >= MAX_FAILURES {
                return Err(BuildError::Host(format!(
                    "more than {MAX_FAILURES} attributes fail to evaluate; the last is {}: {why}",
                    show_attr(&attrs[0])
                )));
            }
            entries.push(Entry::Failed(why));
        }
        Eval::Failed(_) => {
            let (a, b) = attrs.split_at(attrs.len() / 2);
            evaluate_into(flake, system, a, failures, entries)?;
            evaluate_into(flake, system, b, failures, entries)?;
        }
    }
    Ok(())
}

/// Consecutive runs of `attrs`: neighbours share most of their evaluation.
fn chunks(attrs: &[AttrPath]) -> Vec<&[AttrPath]> {
    let mut chunks = Vec::new();
    let (mut start, mut bytes) = (0, 0);
    for (i, a) in attrs.iter().enumerate() {
        // Quotes, brackets and spaces, and room for escapes.
        let len = a.iter().map(|n| nix_string(n).len()).sum::<usize>() + 3;
        if i > start && (i - start == CHUNK_ATTRS || bytes + len > CHUNK_BYTES) {
            chunks.push(&attrs[start..i]);
            (start, bytes) = (i, 0);
        }
        bytes += len;
    }
    if start < attrs.len() {
        chunks.push(&attrs[start..]);
    }
    chunks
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
    /// Lists and evaluates every package of `flake`, `jobs` chunks at a time.
    pub fn build(
        flake: &LockedFlake,
        system: &str,
        jobs: usize,
        mut on_event: impl FnMut(Event),
    ) -> Result<Index, BuildError> {
        let attrs = list(flake, system)?;
        on_event(Event::Listed { attrs: attrs.len() });
        let chunks = chunks(&attrs);
        let (next, failures, stop) = (AtomicUsize::new(0), AtomicUsize::new(0), AtomicBool::new(false));
        let results: Mutex<BTreeMap<usize, Vec<Entry>>> = Mutex::default();
        let (tx, rx) = mpsc::channel::<Result<usize, BuildError>>();
        std::thread::scope(|s| {
            for _ in 0..jobs.max(1).min(chunks.len()) {
                let tx = tx.clone();
                s.spawn(|| {
                    let tx = tx;
                    while !stop.load(Ordering::Relaxed) {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some(chunk) = chunks.get(i) else { break };
                        let mut entries = Vec::with_capacity(chunk.len());
                        let r = evaluate_into(flake, system, chunk, &failures, &mut entries);
                        results.lock().expect("no panics while locked").insert(i, entries);
                        let _ = tx.send(r.map(|()| chunk.len()));
                    }
                });
            }
            drop(tx);
            let mut done = 0;
            let mut first_error = None;
            for r in rx {
                match r {
                    Ok(n) => {
                        done += n;
                        on_event(Event::Evaluated { done, attrs: attrs.len() });
                    }
                    Err(e) => {
                        stop.store(true, Ordering::Relaxed);
                        first_error.get_or_insert(e);
                    }
                }
            }
            first_error.map_or(Ok(()), Err)
        })?;
        let mut body = String::new();
        let results = results.into_inner().expect("no panics while locked");
        for (a, e) in attrs.iter().zip(results.into_values().flatten()) {
            e.write(&show_attr(a), &mut body);
        }
        Ok(Index { url: flake.url.clone(), rev: flake.rev.clone(), system: system.to_owned(), body })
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
                Ok(Some(Index { url, rev: field("rev"), system, body }))
            }
            _ => Ok(None),
        }
    }

    /// Every attribute with its entry, sorted as Nix sorts attribute sets.
    pub fn entries(&self) -> impl Iterator<Item = (&str, Entry)> {
        self.body.lines().filter_map(|l| {
            let (attr, rest) = split_line(l);
            Some((attr, Entry::parse(rest)?))
        })
    }

    pub fn get(&self, attr: &[String]) -> Option<Entry> {
        let attr = show_attr(attr);
        let (_, rest) = self.body.lines().map(split_line).find(|(a, _)| *a == attr)?;
        Entry::parse(rest)
    }

    /// The attributes that have `path` as an output, with the output's name.
    pub fn providers(&self, path: &StorePath) -> Vec<(&str, &str)> {
        let base = path.base_name();
        let mut found = Vec::new();
        for (attr, rest) in self.body.lines().map(split_line) {
            for field in rest.into_iter().flat_map(|r| r.split('\t').skip(1)) {
                if let Some((name, b)) = field.split_once('=') {
                    if b == base {
                        found.push((attr, name));
                    }
                }
            }
        }
        found
    }

    pub fn counts(&self) -> Counts {
        let mut c = Counts::default();
        for (_, rest) in self.body.lines().map(split_line) {
            match rest {
                None => c.refused += 1,
                Some(r) if r.starts_with('!') => c.failed += 1,
                Some(_) => c.packages += 1,
            }
        }
        c
    }
}

fn split_line(l: &str) -> (&str, Option<&str>) {
    l.split_once('\t').map_or((l, None), |(a, r)| (a, Some(r)))
}

/// Where indexes are kept: `$XDG_CACHE_HOME/rhizo/index` or
/// `~/.cache/rhizo/index`.
pub fn directory() -> Result<PathBuf, BuildError> {
    let var = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    let cache = var("XDG_CACHE_HOME").filter(|p| p.is_absolute());
    cache
        .or_else(|| Some(var("HOME")?.join(".cache")))
        .map(|c| c.join("rhizo/index"))
        .ok_or_else(|| BuildError::Usage("neither XDG_CACHE_HOME nor HOME is set".into()))
}

/// The index file for a flake in `dir`. The fingerprint is Nix's own
/// evaluation cache key: it covers the source tree and all locked inputs.
pub fn file(dir: &Path, flake: &LockedFlake, system: &str) -> PathBuf {
    dir.join(format!("{}-{system}.tsv", flake.fingerprint))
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
        assert_eq!(nix_string(r#"a"${b}\"#), r#""a\"\${b}\\""#);
    }

    #[test]
    fn chunks_cover_everything_within_limits() {
        let long = "x".repeat(CHUNK_BYTES / 4);
        let mut attrs: Vec<AttrPath> = (0..CHUNK_ATTRS * 2 + 1).map(|i| vec![format!("a{i}")]).collect();
        attrs.extend((0..10).map(|_| vec![long.clone()]));
        let c = chunks(&attrs);
        assert_eq!(c.concat(), attrs);
        assert!(c.len() > 4 && c.iter().all(|c| !c.is_empty() && c.len() <= CHUNK_ATTRS));
        assert!(c.iter().all(|c| c.iter().map(|a| a[0].len()).sum::<usize>() <= CHUNK_BYTES));
        assert!(chunks(&[]).is_empty());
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
        entries.iter().enumerate().for_each(|(i, e)| e.write(&format!("p{i}"), &mut body));
        let index = Index { url: String::new(), rev: None, system: String::new(), body };
        assert_eq!(index.get(&attr("p0")), Some(Entry::Refused));
        assert_eq!(index.get(&attr("p1")), Some(Entry::Failed("no such thing".into())));
        assert_eq!(index.get(&attr("p2")).as_ref(), Some(&entries[2]));
        assert_eq!(index.get(&attr("p")), None);
        assert_eq!(index.providers(&base("x-man")), [("p2", "man")]);
        assert_eq!(index.counts(), Counts { packages: 1, refused: 1, failed: 1 });
    }
}
