//! `rhizo module neglected`: modules of NixOS that nobody looks after, as far
//! as nixpkgs can tell.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::process::ExitCode;

use rhizo_build::index::show_attr;
use rhizo_nix::{Diagnostic, File, Prelude, Session, UseKind, outline, position, uses};

use crate::module::{Files, nixos_files, nixpkgs};
use crate::query::fail;
use crate::{Opts, check, json_str, threads};

/// A module without a maintainer.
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

/// `rhizo module neglected [--all] [--nixpkgs=FLAKE]`
pub fn run(o: &Opts) -> Result<ExitCode, String> {
    let json = o.has("--json");
    if let Some(a) = o.args.first() {
        return Err(format!("module neglected: unexpected argument {a:?}"));
    }
    let source = match nixpkgs(o)? {
        Ok(found) => found,
        Err(e) => return fail(e, json),
    };
    let files: Files = nixos_files(&source.root)?;
    let list = check::module_list(&source.root.join("nixos/modules"));
    let list = list.ok_or_else(|| format!("{} has no list of modules", source.root.display()))?;
    let list: HashSet<String> = list.iter().map(|name| format!("nixos/modules/{name}")).collect();
    let listed = |name: &str| {
        list.contains(name) || name.strip_suffix("/default.nix").is_some_and(|n| list.contains(n))
    };

    // Trees can't go from one thread to another, so files are parsed twice.
    let read = |i: usize| -> Result<Option<(String, File)>, String> {
        let bytes = fs::read(&files[i].0).map_err(|e| format!("{}: {e}", files[i].1))?;
        let src = String::from_utf8_lossy(&bytes).into_owned();
        Ok(rhizo_nix::parse(&src).ok().map(|file| (src, file)))
    };
    let all: Vec<usize> = (0..files.len()).collect();
    let of_nixos: Vec<usize> = all.iter().copied().filter(|&i| listed(&files[i].1)).collect();
    let outlines = threads::each(&of_nixos, || (), |(), &i| Ok(read(i)?.map(|(_, file)| outline(&file))))?;
    let outlines: Vec<_> = outlines.into_iter().collect::<Result<_, String>>()?;
    let mut modules: Vec<Module> = Vec::new();
    for (&i, outline) in of_nixos.iter().zip(outlines) {
        // Without options there is nothing that others could use.
        if let Some(outline) = outline.filter(|o| !o.maintained && !o.options.is_empty()) {
            modules.push(Module::new(i, &outline.options));
        }
    }
    let found = threads::each(
        &all,
        || (),
        |(), &i| {
            let Some((src, file)) = read(i)? else { return Ok::<_, String>(Vec::new()) };
            Ok(used(&Parsed { words: words(&src).map(str::to_owned).collect(), file }, &modules))
        },
    )?;
    for (i, found) in found.into_iter().enumerate() {
        for m in found? {
            let module = &mut modules[m];
            let is_test = files[i].1.starts_with("nixos/tests/");
            if module.file != i {
                if is_test { &mut module.tests } else { &mut module.users }.push(i);
            }
        }
    }
    let is_neglected = neglected(&modules);
    let unmaintained = modules.len();
    let shown: Vec<(Module, bool)> =
        modules.into_iter().zip(is_neglected).filter(|(_, n)| *n || o.has("--all")).collect();

    let names = match check::names(&source.name) {
        Ok(names) => names,
        Err(e) => return fail(e, json),
    };
    let errors = threads::each(
        &shown,
        || Session::new(Prelude::new(Some(&names))),
        |session, (module, _)| {
            let (path, name) = &files[module.file];
            let src = fs::read_to_string(path).map_err(|e| format!("{name}: {e}"))?;
            let found = check::find(&src, path, session, None)?;
            Ok::<_, String>(found.into_iter().map(|d| (position(&src, d.start), d)).collect::<Vec<_>>())
        },
    )?;

    let (mut wrong, mut count) = (0, 0);
    let errors = errors.into_iter().collect::<Result<Vec<_>, String>>()?;
    let mut lines: Vec<_> = shown.iter().zip(errors).collect();
    lines.sort_by_key(|((module, _), errors)| (errors.is_empty(), &files[module.file].1));
    for ((module, neglected), errors) in lines {
        wrong += usize::from(!errors.is_empty() && *neglected);
        count += usize::from(*neglected);
        let names = |of: &[usize]| of.iter().map(|&i| files[i].1.as_str()).collect::<Vec<_>>();
        let (users, tests) = (names(&module.users), names(&module.tests));
        if json {
            print_json(&files[module.file].1, module, *neglected, &users, &tests, &errors);
        } else {
            outln!("{}: {}", files[module.file].1, module.names().join(", "));
            for (what, files) in [("used by", users), ("tested by", tests)] {
                if !files.is_empty() {
                    outln!("  {what} {}", files.join(", "));
                }
            }
            for ((line, column), d) in errors {
                outln!("  {line}:{column}: {} [{}]", d.message, d.code);
            }
        }
    }
    let total = of_nixos.len();
    if json {
        outln!(
            r#"{{"summary":{{"modules":{total},"unmaintained":{unmaintained},"neglected":{count},"withErrors":{wrong}}}}}"#
        );
    } else {
        outln!(
            "{unmaintained} of {total} modules have options but no maintainer; nothing in NixOS uses or tests \
             {count} of them, and {wrong} of those have errors"
        );
    }
    Ok(ExitCode::SUCCESS)
}

fn print_json(
    file: &str,
    module: &Module,
    neglected: bool,
    users: &[&str],
    tests: &[&str],
    errors: &[((usize, usize), Diagnostic)],
) {
    let list = |all: &[&str]| format!("[{}]", all.iter().map(|s| json_str(s)).collect::<Vec<_>>().join(","));
    let options = module.names();
    let options: Vec<&str> = options.iter().map(String::as_str).collect();
    let error = |((line, column), d): &((usize, usize), Diagnostic)| {
        let message = json_str(&d.message);
        format!(r#"{{"line":{line},"column":{column},"code":"{}","message":{message}}}"#, d.code)
    };
    let errors: Vec<String> = errors.iter().map(error).collect();
    outln!(
        r#"{{"file":{},"options":{},"neglected":{neglected},"usedBy":{},"testedBy":{},"errors":[{}]}}"#,
        json_str(file),
        list(&options),
        list(users),
        list(tests),
        errors.join(",")
    );
}
