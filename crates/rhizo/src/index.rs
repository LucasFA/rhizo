//! `rhizo index`, `rhizo lookup`, `rhizo search` and `rhizo provides`: the
//! index of a flake's packages.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::Path;
use std::process::{Command, ExitCode, Stdio};

use rhizo_build::BuildError;
use rhizo_build::files::{self, Counts, Files};
use rhizo_build::index::{self, Ask, AttrPath, Entry, Index};
use rhizo_build::installable::{self, Pinned};
use rhizo_core::StorePath;
use rhizo_core::json::{self, Json};

use crate::query::fail;
use crate::{Opts, USAGE, cache_and_keys, json_str};

fn system(o: &Opts) -> String {
    o.value("--system").map_or_else(installable::system, str::to_owned)
}

/// Evaluates something in a process of its own, `rhizo index-worker`, which
/// gives its memory back at the end.
pub fn ask(flake: &Pinned, system: &str, ask: Ask) -> Result<Json, BuildError> {
    let text = |s: &str| Json::String(s.to_owned());
    let what = match ask {
        Ask::Apply(function) => text(function),
        Ask::At(attrs) => Json::Array(
            attrs.iter().map(|path| Json::Array(path.iter().map(|n| text(n)).collect())).collect(),
        ),
    };
    let question = BTreeMap::from([
        ("flake".to_owned(), flake.to_json()),
        ("system".to_owned(), text(system)),
        ("ask".to_owned(), what),
    ]);
    let mut worker = Command::new(std::env::current_exe()?)
        .arg("index-worker")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    // It reads all of that before it says anything.
    worker.stdin.take().expect("piped").write_all(Json::Object(question).dump().as_bytes())?;
    let out = worker.wait_with_output()?;
    let answer = std::str::from_utf8(&out.stdout).ok().and_then(|text| json::parse(text).ok());
    match answer {
        Some(answer) if out.status.success() => Ok(answer),
        _ if out.status.code().is_none() => Err(BuildError::Host(format!(
            "an evaluation was killed ({}); if memory ran out, run fewer jobs",
            out.status
        ))),
        Some(error) => {
            let field = |key: &str| error.get(key).and_then(Json::as_str).unwrap_or("?").to_owned();
            // There are only a few of these, and one is the last thing we do.
            Err(BuildError::Eval { code: field("code").leak(), message: field("message") })
        }
        None => Err(BuildError::Host(String::from_utf8_lossy(&out.stderr).trim().to_owned())),
    }
}

/// The other side of [`ask`].
pub fn worker() -> Result<ExitCode, String> {
    let question = std::io::read_to_string(std::io::stdin()).map_err(|e| e.to_string())?;
    let question = json::parse(&question)?;
    let path = |v: &Json| v.as_array()?.iter().map(|n| n.as_str().map(str::to_owned)).collect();
    let parsed = (|| {
        let what = question.get("ask")?;
        let attrs: Vec<AttrPath> = match what.as_array() {
            Some(attrs) => attrs.iter().map(path).collect::<Option<_>>()?,
            None => Vec::new(),
        };
        let flake = Pinned::from_json(question.get("flake")?)?;
        Some((flake, question.get("system")?.as_str()?, what.as_str(), attrs))
    })();
    let (flake, system, function, attrs) = parsed.ok_or("index-worker: not a question")?;
    let answer = index::answer(&flake, system, function.map_or(Ask::At(&attrs), Ask::Apply));
    match answer {
        Ok(answer) => outln!("{}", answer.dump()),
        Err(e) => {
            outln!(r#"{{"code":{},"message":{}}}"#, json_str(e.code()), json_str(&e.to_string()));
            return Ok(ExitCode::FAILURE);
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// `rhizo index [<flake>]`: builds the index unless it is already there.
pub fn build(o: &Opts) -> Result<ExitCode, String> {
    let json = o.has("--json");
    let flake_ref = match o.args[..] {
        [] => "nixpkgs",
        [f] => f,
        _ => return Err(format!("index: expected at most one flake reference\n\n{USAGE}")),
    };
    let jobs = o.count("--jobs")?.unwrap_or_else(index::default_jobs);
    let result = (|| {
        let (flake, system) = (Pinned::find(flake_ref)?, system(o));
        let file = index::file(&index::directory()?, &flake, &system);
        let cached = if o.has("--refresh") { None } else { Index::load(&file)? };
        let built = cached.is_none();
        let index = match cached {
            Some(i) => i,
            None => {
                let worker = |question: Ask| ask(&flake, &system, question);
                let i = Index::build(&flake, &system, jobs, &worker, |p| match (p.done, p.attrs) {
                    (done, attrs) if json => {
                        outln!(r#"{{"event":"evaluated","done":{done},"attrs":{attrs}}}"#)
                    }
                    (done, attrs) => eprintln!("  {done}/{attrs}"),
                })?;
                i.save(&file)?;
                i
            }
        };
        let (c, file) = (index.counts(), file.display().to_string());
        if json {
            outln!(
                r#"{{"index":{{"url":{},"rev":{},"system":{},"file":{},"built":{built},"packages":{},"refused":{},"failed":{}}}}}"#,
                json_str(&index.url),
                index.rev.as_deref().map_or("null".into(), json_str),
                json_str(&index.system),
                json_str(&file),
                c.packages,
                c.refused,
                c.failed
            );
        } else {
            outln!("{}", index.url);
            outln!(
                "{}: {} packages, {} refused (unfree, broken, …), {} failed to evaluate",
                index.system,
                c.packages,
                c.refused,
                c.failed
            );
            outln!("{file}{}", if built { "" } else { "  (already built)" });
        }
        if o.has("--files") {
            list_files(&index, Path::new(&file), o)?;
        }
        Ok(ExitCode::SUCCESS)
    })();
    result.or_else(|e| fail(e, json))
}

/// `--files`: also gets the lists of files, for `provides`.
fn list_files(index: &Index, file: &Path, o: &Opts) -> Result<(), BuildError> {
    let json = o.has("--json");
    let file = files::file(file);
    let cached = if o.has("--refresh") { None } else { Files::load(&file)? };
    let built = cached.is_none();
    let (files, unknown) = match cached {
        Some(files) => (files, None),
        None => {
            let (cache, _) = cache_and_keys(o).map_err(BuildError::Usage)?;
            let (files, unknown) = Files::build(index, &cache, |done, paths| {
                if json {
                    outln!(r#"{{"event":"listed","done":{done},"paths":{paths}}}"#);
                } else {
                    eprintln!("  files of {done}/{paths} paths");
                }
            })?;
            files.save(&file)?;
            (files, Some(unknown))
        }
    };
    let (Counts { paths, files }, name) = (files.counts(), file.display());
    if json {
        outln!(
            r#"{{"files":{{"file":{},"built":{built},"paths":{paths},"files":{files},"unknown":{}}}}}"#,
            json_str(&name.to_string()),
            unknown.map_or("null".into(), |n| n.to_string())
        );
        return Ok(());
    }
    let unknown = unknown.map(|n| format!("; the cache has no list for {n} others")).unwrap_or_default();
    outln!("{files} programs, libraries and headers in {paths} paths{unknown}");
    outln!("{name}{}", if built { "" } else { "  (already built)" });
    Ok(())
}

/// `rhizo provides [--flake=FLAKE] [--most=N] <file>...`: the packages that
/// have a file.
pub fn provides(o: &Opts) -> Result<ExitCode, String> {
    let json = o.has("--json");
    if o.args.is_empty() || o.args.iter().any(|f| f.trim_matches('/').is_empty()) {
        return Err(format!("provides: expected the name of a file\n\n{USAGE}"));
    }
    let most = o.count("--most")?.unwrap_or(20);
    let result = (|| {
        let flake = Pinned::find(o.value("--flake").unwrap_or("nixpkgs"))?;
        let system = system(o);
        let file = index::file(&index::directory()?, &flake, &system);
        let missing = || BuildError::NoIndex(format!("the files of {} on {system}", flake.url()));
        let index = Index::load(&file)?.ok_or_else(missing)?;
        let files = Files::load(&files::file(&file))?.ok_or_else(missing)?;
        let mut all = true;
        for query in &o.args {
            let found = files.find(query, &index);
            all &= !found.is_empty();
            for f in found.iter().take(most) {
                let shown = |(attr, output): &(String, String)| format!("{attr}^{output}");
                if json {
                    let attrs: Vec<String> = f.attrs.iter().map(|a| json_str(&shown(a))).collect();
                    outln!(
                        r#"{{"query":{},"file":{},"path":{},"installables":[{}]}}"#,
                        json_str(query),
                        json_str(&f.file),
                        json_str(&f.path.to_string()),
                        attrs.join(",")
                    );
                } else {
                    let more = match f.attrs.len() {
                        0 | 1 => String::new(),
                        n => format!("  (and {} other names)", n - 1),
                    };
                    let attr = f.attrs.first().map(shown).unwrap_or_default();
                    outln!("{attr}  {}{more}", f.file);
                }
            }
            let shown = found.len().min(most);
            if json {
                let n = found.len();
                outln!(r#"{{"summary":{{"query":{},"found":{n},"shown":{shown}}}}}"#, json_str(query));
            } else if found.is_empty() {
                outln!("no package has {query}");
            } else if shown < found.len() {
                outln!("{shown} of {} files; --most=N shows more", found.len());
            }
        }
        Ok(ExitCode::from(if all { 0 } else { 1 }))
    })();
    result.or_else(|e| fail(e, json))
}

fn load(flake_ref: &str, o: &Opts) -> Result<Index, BuildError> {
    let (flake, system) = (Pinned::find(flake_ref)?, system(o));
    Index::load(&index::file(&index::directory()?, &flake, &system))?
        .ok_or_else(|| BuildError::NoIndex(format!("{} on {system}", flake.url())))
}

/// `rhizo search [--flake=FLAKE] [--most=N] <word>...`: packages by name,
/// main program and description.
pub fn search(o: &Opts) -> Result<ExitCode, String> {
    let json = o.has("--json");
    if o.args.iter().all(|w| w.is_empty()) {
        return Err(format!("search: expected a word\n\n{USAGE}"));
    }
    let most = o.count("--most")?.unwrap_or(20);
    let index = match load(o.value("--flake").unwrap_or("nixpkgs"), o) {
        Ok(index) => index,
        Err(e) => return fail(e, json),
    };
    let found = index.search(&o.args);
    for m in found.iter().take(most) {
        let (attr, about) = (&m.attrs[0], &m.about);
        let status = match m.entry {
            Entry::Package { .. } => "ok",
            Entry::Refused => "refused",
            Entry::Failed(_) => "failed",
        };
        if json {
            let also: Vec<String> = m.attrs[1..].iter().map(|a| json_str(a)).collect();
            outln!(
                r#"{{"attr":{},"also":[{}],"name":{},"version":{},"program":{},"description":{},"status":"{status}"}}"#,
                json_str(attr),
                also.join(","),
                json_str(&about.name),
                json_str(&about.version),
                json_str(&about.program),
                json_str(&about.description)
            );
            continue;
        }
        let version = if about.version.is_empty() { "" } else { " " }.to_owned() + &about.version;
        let program = match &*about.program {
            "" => String::new(),
            p => format!("  runs {p}"),
        };
        let refused = if status == "ok" { "" } else { "  (refused: unfree, broken, …)" };
        outln!("{attr}{version}{program}{refused}");
        if !about.description.is_empty() {
            outln!("  {}", about.description);
        }
    }
    let shown = found.len().min(most);
    if json {
        outln!(r#"{{"summary":{{"found":{},"shown":{shown}}}}}"#, found.len());
    } else if shown < found.len() {
        outln!("{shown} of {} packages; --most=N shows more", found.len());
    }
    Ok(ExitCode::from(if found.is_empty() { 1 } else { 0 }))
}

/// `rhizo lookup <flake> <attr|store path>...`: attributes to store paths and
/// back, from the index alone.
pub fn lookup(o: &Opts) -> Result<ExitCode, String> {
    let json = o.has("--json");
    let [flake_ref, ref queries @ ..] = o.args[..] else {
        return Err(format!("lookup: expected a flake reference\n\n{USAGE}"));
    };
    if queries.is_empty() {
        return Err(format!("lookup: expected an attribute or a store path\n\n{USAGE}"));
    }
    let result = (|| {
        let index = load(flake_ref, o)?;
        let mut all = true;
        for q in queries {
            all &= if q.starts_with('/') { providers(&index, q, json)? } else { outputs(&index, q, json)? };
        }
        Ok(ExitCode::from(if all { 0 } else { 1 }))
    })();
    result.or_else(|e| fail(e, json))
}

fn outputs(index: &Index, query: &str, json: bool) -> Result<bool, BuildError> {
    let attr = index::parse_attr(query)
        .ok_or_else(|| BuildError::Usage(format!("{query:?} is not an attribute path")))?;
    let entry = index.get(&attr);
    let q = json_str(query);
    match &entry {
        Some(Entry::Package { install, outputs }) if json => {
            let install: Vec<String> = install.iter().map(|o| json_str(o)).collect();
            let outputs: Vec<String> = outputs
                .iter()
                .map(|(o, p)| format!("{}:{}", json_str(o), json_str(&p.to_string())))
                .collect();
            outln!(
                r#"{{"attr":{q},"status":"ok","install":[{}],"outputs":{{{}}}}}"#,
                install.join(","),
                outputs.join(",")
            );
        }
        Some(Entry::Package { install, outputs }) => {
            for (o, p) in outputs {
                outln!(
                    "{query}^{o}  {p}{}",
                    if install.contains(o) { "" } else { "  (not installed by default)" }
                );
            }
        }
        Some(Entry::Refused) if json => outln!(r#"{{"attr":{q},"status":"refused"}}"#),
        Some(Entry::Refused) => outln!("{query}  refused by the flake (unfree, broken, insecure, …)"),
        Some(Entry::Failed(why)) if json => {
            outln!(r#"{{"attr":{q},"status":"failed","message":{}}}"#, json_str(why))
        }
        Some(Entry::Failed(why)) => outln!("{query}  fails to evaluate: {why}"),
        None if json => outln!(r#"{{"attr":{q},"status":"unknown"}}"#),
        None => outln!("{query}  not in the index"),
    }
    Ok(matches!(entry, Some(Entry::Package { .. })))
}

fn providers(index: &Index, query: &str, json: bool) -> Result<bool, BuildError> {
    let path = StorePath::parse(query).map_err(|e| BuildError::Usage(e.to_string()))?;
    let found = index.providers(&path);
    if json {
        let attrs: Vec<String> = found
            .iter()
            .map(|(a, o)| format!(r#"{{"attr":{},"output":{}}}"#, json_str(a), json_str(o)))
            .collect();
        outln!(r#"{{"path":{},"attrs":[{}]}}"#, json_str(query), attrs.join(","));
    } else if found.is_empty() {
        outln!("{query}  is no package's output in the index");
    } else {
        found.iter().for_each(|(a, o)| outln!("{query}  {a}^{o}"));
    }
    Ok(!found.is_empty())
}
