//! `rhizo module list`: the modules of NixOS, with who looks after them, what
//! uses and tests them, and what is wrong in them, as far as we can tell.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::process::ExitCode;

use rhizo_build::BuildError;
use rhizo_build::index::show_attr;
use rhizo_nix::{Diagnostic, File, Names, Outline, Prelude, Session, UseKind, outline, position, uses};

use crate::module::{Files, Nixpkgs, nixos_files, nixpkgs};
use crate::query::fail;
use crate::{Opts, check, json_str, threads};

/// The files of NixOS in a nixpkgs.
struct Nixos {
    files: Files,
    /// Which of them the module list has.
    modules: Vec<usize>,
    names: Names,
    _source: Nixpkgs,
}

impl Nixos {
    /// The nixpkgs that the options name, or that we are in.
    fn find(o: &Opts) -> Result<Result<Nixos, BuildError>, String> {
        let source = match nixpkgs(o)? {
            Ok(found) => found,
            Err(e) => return Ok(Err(e)),
        };
        let mut files = nixos_files(&source.root)?;
        files.sort_by(|a, b| a.1.cmp(&b.1));
        let list = check::module_list(&source.root.join("nixos/modules"));
        let list = list.ok_or_else(|| format!("{} has no list of modules", source.root.display()))?;
        let list: HashSet<String> = list.iter().map(|name| format!("nixos/modules/{name}")).collect();
        let listed = |name: &str| {
            list.contains(name) || name.strip_suffix("/default.nix").is_some_and(|n| list.contains(n))
        };
        let modules = (0..files.len()).filter(|&i| listed(&files[i].1)).collect();
        let names = check::names(&source.name);
        Ok(names.map(|names| Nixos { files, modules, names, _source: source }))
    }

    fn name(&self, file: usize) -> &str {
        &self.files[file].1
    }

    /// The text of a file, and what it is as Nix, if it is valid.
    fn read(&self, file: usize) -> Result<(String, Option<File>), String> {
        let bytes = fs::read(&self.files[file].0).map_err(|e| format!("{}: {e}", self.name(file)))?;
        let src = String::from_utf8_lossy(&bytes).into_owned();
        let parsed = rhizo_nix::parse(&src).ok();
        Ok((src, parsed))
    }

    /// The errors that `rhizo check` finds in each of these files, and its hints
    /// if they are wanted.
    fn errors(&self, files: &[usize], hints: bool) -> Result<Vec<Errors>, String> {
        let new = || Session::new(Prelude::new(Some(&self.names)));
        let found = threads::each(files, new, |session, &i| {
            let (src, _) = self.read(i)?;
            let found = check::find(&src, &self.files[i].0, session, None)?;
            Ok(found.into_iter().filter(|d| hints || !d.hint).map(|d| (position(&src, d.start), d)).collect())
        })?;
        found.into_iter().collect()
    }
}

/// With their lines and columns.
type Errors = Vec<((usize, usize), Diagnostic)>;

struct Module {
    file: usize,
    /// It has a maintainer or a team; `None` if it isn't valid Nix.
    maintained: Option<bool>,
    /// Its options, as sets such as `services.nginx` and the names in them
    /// that this module declares.
    options: BTreeMap<Vec<String>, BTreeSet<String>>,
    /// Files that set or read them, tests apart.
    users: Vec<usize>,
    tests: Vec<usize>,
}

impl Module {
    fn new(file: usize, outline: Option<Outline>) -> Module {
        let maintained = outline.as_ref().map(|o| o.maintained);
        let mut options: BTreeMap<Vec<String>, BTreeSet<String>> = BTreeMap::new();
        for name in outline.iter().flat_map(|o| &o.options) {
            let Some((last, set)) = name.split_last() else { continue };
            options.entry(set.to_vec()).or_default().insert(last.clone());
        }
        // `services.a.b` belongs to `services.a`, if that has options itself.
        // In `services` there are too many others.
        let sets: Vec<Vec<String>> = options.keys().cloned().collect();
        for set in sets {
            let above = (2..set.len()).map(|n| &set[..n]).find(|above| options.contains_key(*above));
            if let Some(above) = above.map(<[String]>::to_vec) {
                options.remove(&set);
                options.entry(above.clone()).or_default().insert(set[above.len()].clone());
            }
        }
        Module { file, maintained, options, users: Vec::new(), tests: Vec::new() }
    }

    /// `services.nginx`, or for a single option its whole name.
    fn names(&self) -> Vec<String> {
        let name = |(set, names): (&Vec<String>, &BTreeSet<String>)| {
            if set.len() > 1 && names.len() > 1 {
                return vec![show_attr(set)];
            }
            names
                .iter()
                .map(|name| show_attr(&[set.as_slice(), std::slice::from_ref(name)].concat()))
                .collect()
        };
        self.options.iter().flat_map(name).collect()
    }
}

/// A file as text, the words in it, and parsed.
struct Parsed {
    words: HashSet<String>,
    file: File,
}

fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !c.is_alphanumeric() && !"_-'".contains(c)).filter(|word| !word.is_empty())
}

/// Which of the modules a file uses.
fn used(parsed: &Parsed, modules: &[Module]) -> Vec<usize> {
    let has = |name: &String| words(name).all(|word| parsed.words.contains(word));
    let mut known = BTreeMap::new();
    let mut uses_one = |module: &Module| {
        module.options.iter().any(|(set, names)| {
            if !set.iter().all(has) || !(set.len() > 1 || names.iter().any(has)) {
                return false;
            }
            let found = known.entry(set.clone()).or_insert_with(|| uses(&parsed.file, set));
            let kind = |kind| matches!(kind, UseKind::Sets | UseKind::Reads);
            // All of `services` says nothing about one of them.
            let this = |option: &[String]| match option.get(set.len()) {
                Some(name) => names.contains(name),
                None => set.len() > 1,
            };
            found.iter().any(|u| kind(u.kind) && this(&u.option))
        })
    };
    modules.iter().enumerate().filter(|(_, m)| uses_one(m)).map(|(i, _)| i).collect()
}

/// Takes those away that something else uses, unless that is only others of
/// these: then none of them is needed.
fn unused(mut modules: Vec<Module>) -> Vec<Module> {
    loop {
        let files: HashSet<usize> = modules.iter().map(|m| m.file).collect();
        modules.retain(|m| m.users.iter().all(|user| files.contains(user)));
        if modules.len() == files.len() {
            return modules;
        }
    }
}

/// All modules, with what uses and tests each.
fn modules(nixos: &Nixos) -> Result<Vec<Module>, String> {
    // Trees can't go from one thread to another, so files are parsed twice.
    let outlines =
        threads::each(&nixos.modules, || (), |(), &i| Ok(nixos.read(i)?.1.map(|file| outline(&file))))?;
    let outlines: Vec<_> = outlines.into_iter().collect::<Result<_, String>>()?;
    let mut modules: Vec<Module> =
        nixos.modules.iter().zip(outlines).map(|(&i, outline)| Module::new(i, outline)).collect();
    let all: Vec<usize> = (0..nixos.files.len()).collect();
    let found = threads::each(
        &all,
        || (),
        |(), &i| {
            let (src, Some(file)) = nixos.read(i)? else { return Ok::<_, String>(Vec::new()) };
            Ok(used(&Parsed { words: words(&src).map(str::to_owned).collect(), file }, &modules))
        },
    )?;
    for (i, found) in found.into_iter().enumerate() {
        for m in found? {
            let module = &mut modules[m];
            let is_test = nixos.name(i).starts_with("nixos/tests/");
            if module.file != i {
                if is_test { &mut module.tests } else { &mut module.users }.push(i);
            }
        }
    }
    Ok(modules)
}

/// `rhizo module list [--unmaintained] [--untested] [--unused] [--errors]
/// [--hints] [--nixpkgs=FLAKE]`
pub fn run(o: &Opts) -> Result<ExitCode, String> {
    let json = o.has("--json");
    if let Some(a) = o.args.first() {
        return Err(format!("module list: unexpected argument {a:?}"));
    }
    let nixos = match Nixos::find(o)? {
        Ok(found) => found,
        Err(e) => return fail(e, json),
    };
    let mut modules = modules(&nixos)?;
    let total = modules.len();
    if o.has("--unmaintained") {
        modules.retain(|m| m.maintained == Some(false));
    }
    if o.has("--untested") || o.has("--unused") {
        // Without options we can't tell.
        modules.retain(|m| !m.options.is_empty());
    }
    if o.has("--untested") {
        modules.retain(|m| m.tests.is_empty());
    }
    if o.has("--unused") {
        modules = unused(modules);
    }
    let hints = o.has("--hints");
    let errors = nixos.errors(&modules.iter().map(|m| m.file).collect::<Vec<_>>(), hints)?;
    let mut lines: Vec<_> = modules.iter().zip(errors).collect();
    if o.has("--errors") {
        lines.retain(|(_, errors)| !errors.is_empty());
    }

    let with =
        |hint: bool| lines.iter().filter(|(_, found)| found.iter().any(|(_, d)| d.hint == hint)).count();
    let (listed, wrong, unsure) = (lines.len(), with(false), with(true));
    for (module, errors) in lines {
        let names = |of: &[usize]| of.iter().map(|&i| nixos.name(i).to_owned()).collect::<Vec<_>>();
        let (file, options) = (nixos.name(module.file), module.names());
        let (users, tests) = (names(&module.users), names(&module.tests));
        if json {
            let error = |((line, column), d): &((usize, usize), Diagnostic)| {
                let message = json_str(&d.message);
                format!(r#"{{"line":{line},"column":{column},"code":"{}","message":{message}}}"#, d.code)
            };
            let all = |hint: bool| {
                errors.iter().filter(|(_, d)| d.hint == hint).map(error).collect::<Vec<_>>().join(",")
            };
            let unsure = if hints { format!(r#","hints":[{}]"#, all(true)) } else { String::new() };
            outln!(
                r#"{{"file":{},"options":{},"maintained":{},"usedBy":{},"testedBy":{},"errors":[{}]{unsure}}}"#,
                json_str(file),
                json_list(&options),
                module.maintained.map_or("null".to_owned(), |m| m.to_string()),
                json_list(&users),
                json_list(&tests),
                all(false)
            );
        } else {
            let options =
                if options.is_empty() { String::new() } else { format!(": {}", options.join(", ")) };
            let maintained = match module.maintained {
                Some(true) => "maintained",
                Some(false) => "no maintainer",
                None => "maintainer unknown",
            };
            outln!("{file}{options} ({maintained})");
            for (what, files) in [("used by", users), ("tested by", tests)] {
                if !files.is_empty() {
                    outln!("  {what} {}", files.join(", "));
                }
            }
            for ((line, column), d) in errors {
                let hint = if d.hint { "hint: " } else { "" };
                outln!("  {line}:{column}: {hint}{} [{}]", d.message, d.code);
            }
        }
    }
    if json {
        let unsure = if hints { format!(r#","withHints":{unsure}"#) } else { String::new() };
        outln!(r#"{{"summary":{{"modules":{total},"listed":{listed},"withErrors":{wrong}{unsure}}}}}"#);
    } else {
        let unsure = if hints { format!(", and {unsure} have hints") } else { String::new() };
        outln!(
            "{listed} of the {total} modules in NixOS are listed, and {wrong} of those have errors{unsure}"
        );
    }
    Ok(ExitCode::SUCCESS)
}

fn json_list(all: &[String]) -> String {
    format!("[{}]", all.iter().map(|s| json_str(s)).collect::<Vec<_>>().join(","))
}
