//! `rhizo module neglected`, `unmaintained` and `broken`: which modules of NixOS
//! need somebody, as far as nixpkgs and the checker can tell.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::process::ExitCode;

use rhizo_build::BuildError;
use rhizo_build::index::show_attr;
use rhizo_nix::{Diagnostic, File, Names, Prelude, Session, UseKind, outline, position, uses};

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
        let files = nixos_files(&source.root)?;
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

    /// What `rhizo check` finds in each of these files.
    fn errors(&self, files: &[usize]) -> Result<Vec<Errors>, String> {
        let new = || Session::new(Prelude::new(Some(&self.names)));
        let found = threads::each(files, new, |session, &i| {
            let (src, _) = self.read(i)?;
            let found = check::find(&src, &self.files[i].0, session, None)?;
            Ok(found.into_iter().map(|d| (position(&src, d.start), d)).collect())
        })?;
        found.into_iter().collect()
    }
}

/// With their lines and columns.
type Errors = Vec<((usize, usize), Diagnostic)>;

/// A module that has options.
struct Module {
    file: usize,
    /// Its options, as sets such as `services.nginx` and the names in them
    /// that this module declares.
    options: BTreeMap<Vec<String>, BTreeSet<String>>,
    /// Files that set or read them, tests apart.
    users: Vec<usize>,
    tests: Vec<usize>,
}

impl Module {
    fn new(file: usize, names: &[Vec<String>]) -> Module {
        let mut options: BTreeMap<Vec<String>, BTreeSet<String>> = BTreeMap::new();
        for name in names {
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
        Module { file, options, users: Vec::new(), tests: Vec::new() }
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

/// Takes those away that a test or another module uses, unless that is only
/// one of the rest: neither is needed then.
fn neglected(modules: &[Module]) -> Vec<bool> {
    let mut listed: Vec<bool> = modules.iter().map(|m| m.tests.is_empty()).collect();
    loop {
        let files: HashSet<usize> =
            modules.iter().zip(&listed).filter(|(_, l)| **l).map(|(m, _)| m.file).collect();
        let needed = |m: &Module| m.users.iter().any(|user| !files.contains(user));
        let before = files.len();
        modules.iter().zip(&mut listed).for_each(|(m, l)| *l &= !needed(m));
        if listed.iter().filter(|l| **l).count() == before {
            return listed;
        }
    }
}

/// The modules that have options, but no maintainer, with what uses and tests
/// each.
fn without_maintainer(nixos: &Nixos) -> Result<Vec<Module>, String> {
    // Trees can't go from one thread to another, so files are parsed twice.
    let outlines =
        threads::each(&nixos.modules, || (), |(), &i| Ok(nixos.read(i)?.1.map(|file| outline(&file))))?;
    let outlines: Vec<_> = outlines.into_iter().collect::<Result<_, String>>()?;
    let mut modules: Vec<Module> = Vec::new();
    for (&i, outline) in nixos.modules.iter().zip(outlines) {
        // Without options there is nothing that others could use.
        if let Some(outline) = outline.filter(|o| !o.maintained && !o.options.is_empty()) {
            modules.push(Module::new(i, &outline.options));
        }
    }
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

/// `rhizo module neglected [--nixpkgs=FLAKE]`, or with `all`
/// `rhizo module unmaintained [--broken] [--nixpkgs=FLAKE]`
pub fn unmaintained(o: &Opts, all: bool) -> Result<ExitCode, String> {
    let json = o.has("--json");
    if let Some(a) = o.args.first() {
        let command = if all { "unmaintained" } else { "neglected" };
        return Err(format!("module {command}: unexpected argument {a:?}"));
    }
    let nixos = match Nixos::find(o)? {
        Ok(found) => found,
        Err(e) => return fail(e, json),
    };
    let modules = without_maintainer(&nixos)?;
    let (total, unmaintained) = (nixos.modules.len(), modules.len());
    let is_neglected = neglected(&modules);
    let count = is_neglected.iter().filter(|n| **n).count();
    let shown: Vec<(Module, bool)> =
        modules.into_iter().zip(is_neglected).filter(|(_, neglected)| all || *neglected).collect();
    let errors = nixos.errors(&shown.iter().map(|(module, _)| module.file).collect::<Vec<_>>())?;

    let wrong = errors.iter().filter(|e| !e.is_empty()).count();
    let mut lines: Vec<_> = shown.iter().zip(errors).collect();
    if o.has("--broken") {
        lines.retain(|(_, errors)| !errors.is_empty());
    }
    lines.sort_by_key(|((module, _), errors)| (errors.is_empty(), nixos.name(module.file)));
    for ((module, neglected), errors) in lines {
        let names = |of: &[usize]| of.iter().map(|&i| nixos.name(i).to_owned()).collect::<Vec<_>>();
        let (file, options) = (nixos.name(module.file), module.names());
        let (users, tests) = (names(&module.users), names(&module.tests));
        if json {
            outln!(
                r#"{{"file":{},"options":{},"neglected":{neglected},"usedBy":{},"testedBy":{},"errors":{}}}"#,
                json_str(file),
                json_list(&options),
                json_list(&users),
                json_list(&tests),
                json_errors(&errors)
            );
        } else {
            outln!("{file}: {}", options.join(", "));
            for (what, files) in [("used by", users), ("tested by", tests)] {
                if !files.is_empty() {
                    outln!("  {what} {}", files.join(", "));
                }
            }
            print_errors(&errors);
        }
    }
    if json {
        outln!(
            r#"{{"summary":{{"modules":{total},"unmaintained":{unmaintained},"neglected":{count},"withErrors":{wrong}}}}}"#
        );
    } else if all {
        outln!(
            "{unmaintained} of {total} modules have options but no maintainer; {wrong} of them have errors, and \
             nothing in NixOS uses or tests {count} of them"
        );
    } else {
        outln!(
            "{unmaintained} of {total} modules have options but no maintainer; nothing in NixOS uses or tests \
             {count} of them, and {wrong} of those have errors"
        );
    }
    Ok(ExitCode::SUCCESS)
}

/// `rhizo module broken [--nixpkgs=FLAKE]`
pub fn broken(o: &Opts) -> Result<ExitCode, String> {
    let json = o.has("--json");
    if let Some(a) = o.args.first() {
        return Err(format!("module broken: unexpected argument {a:?}"));
    }
    let nixos = match Nixos::find(o)? {
        Ok(found) => found,
        Err(e) => return fail(e, json),
    };
    let errors = nixos.errors(&nixos.modules)?;
    let mut broken: Vec<_> =
        nixos.modules.iter().copied().zip(errors).filter(|(_, e)| !e.is_empty()).collect();
    broken.sort_by_key(|(i, _)| nixos.name(*i));
    let (total, wrong, mut count) = (nixos.modules.len(), broken.len(), 0);
    for (i, errors) in broken {
        // A file that isn't valid Nix says nothing about itself.
        let outline = nixos.read(i)?.1.map(|file| outline(&file));
        let maintained = outline.as_ref().map(|o| o.maintained);
        count += usize::from(maintained == Some(true));
        let options = outline.map(|o| Module::new(i, &o.options).names()).unwrap_or_default();
        let file = nixos.name(i);
        if json {
            outln!(
                r#"{{"file":{},"options":{},"maintained":{},"errors":{}}}"#,
                json_str(file),
                json_list(&options),
                maintained.map_or("null".to_owned(), |m| m.to_string()),
                json_errors(&errors)
            );
        } else {
            let options =
                if options.is_empty() { String::new() } else { format!(": {}", options.join(", ")) };
            let who = match maintained {
                Some(true) => " (maintained)",
                Some(false) => " (no maintainer)",
                None => "",
            };
            outln!("{file}{options}{who}");
            print_errors(&errors);
        }
    }
    if json {
        outln!(r#"{{"summary":{{"modules":{total},"withErrors":{wrong},"maintained":{count}}}}}"#);
    } else {
        outln!("{wrong} of {total} modules have errors, and {count} of those have a maintainer");
    }
    Ok(ExitCode::SUCCESS)
}

fn print_errors(errors: &Errors) {
    for ((line, column), d) in errors {
        outln!("  {line}:{column}: {} [{}]", d.message, d.code);
    }
}

fn json_errors(errors: &Errors) -> String {
    let error = |((line, column), d): &((usize, usize), Diagnostic)| {
        let message = json_str(&d.message);
        format!(r#"{{"line":{line},"column":{column},"code":"{}","message":{message}}}"#, d.code)
    };
    format!("[{}]", errors.iter().map(error).collect::<Vec<_>>().join(","))
}

fn json_list(all: &[String]) -> String {
    format!("[{}]", all.iter().map(|s| json_str(s)).collect::<Vec<_>>().join(","))
}
