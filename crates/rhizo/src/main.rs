//! `rhizo`: the command-line interface.
//!
//! Every command prints human-readable text by default and newline-delimited
//! JSON with `--json`. Exit codes: 0 success, 1 a check or operation failed,
//! 2 usage or input error.

/// `print!` and `println!` that exit quietly when stdout is closed (as in
/// `rhizo closure … | head`) instead of panicking.
macro_rules! out {
    ($($t:tt)*) => {{
        use std::io::Write as _;
        if let Err(e) = write!(std::io::stdout(), $($t)*) {
            $crate::stdout_failed(e)
        }
    }};
}

macro_rules! outln {
    ($($t:tt)*) => {{
        use std::io::Write as _;
        if let Err(e) = writeln!(std::io::stdout(), $($t)*) {
            $crate::stdout_failed(e)
        }
    }};
}

mod build;
mod check;
mod clean;
mod eval;
mod flake;
mod follows;
mod index;
mod lsp;
mod mcp;
mod module;
mod module_list;
mod options;
mod plan;
mod profile;
mod query;
mod run;
mod sbom;
mod threads;

use std::io::{self, Write};
use std::path::Path;
use std::process::ExitCode;

use rhizo_cache::keys::{self, PublicKey};
use rhizo_cache::substitute::{self, Event, StoreRoot};
use rhizo_cache::{BinaryCache, CacheError};
use rhizo_core::StorePath;
use rhizo_core::store::{Checker, DrvCheck};
use rhizo_core::{nar, nixbase32};

pub(crate) const USAGE: &str = "\
usage: rhizo <command> [options]

commands:
  nar dump <path>                     write the NAR serialization of <path> to stdout
  nar hash [--json] <path>...         print the NAR hash and size of each <path>
  drv check [--closure] [--json] <drv>...
                                      check that rhizo computes the same .drv and
                                      output paths as Nix recorded; with --closure,
                                      also every derivation the given ones depend on
  run [--store-root=DIR] [--cache=URL] [--trusted-key=...]... <installable> [-- <argument>...]
                                      run the app, or the main program of the package, that
                                      `nix run` would, downloading or building what is
                                      needed. That goes into rhizo's own cache by default,
                                      where `clean` removes it after some time. A program
                                      in the store root (/nix/store/…/bin/hello) runs without
                                      evaluating anything
  shell [--store-root=DIR] [--cache=URL] [--trusted-key=...]... <installable>... [-- <command>...]
                                      run a shell, or the command, with the programs of the
                                      installables
  develop [--store-root=DIR] [--cache=URL] [--trusted-key=...]... [<installable>] [-- <command>...]
                                      run a shell, or the command, in the environment that
                                      `nix develop` gives: that of a flake's `devShells`, or
                                      of a package's build (default: the flake here). These
                                      three don't take --json: the output is that of the
                                      program
  install [--json] [--dry-run] [--plan=ID] [--jobs=N] [--profile=DIR] [--cache=URL]
        [--trusted-key=NAME:KEY]... <installable>...
                                      install packages, or other versions of them, for
                                      the current user. Their programs are in
                                      ~/.local/share/rhizo/current/bin, which has to be in
                                      the PATH; --profile is another place than
                                      ~/.local/share/rhizo
  upgrade [--json] [--dry-run] [--plan=ID] [--jobs=N] [--profile=DIR] [--cache=URL]
        [--trusted-key=NAME:KEY]... [<name>...]
                                      install what the flakes of all packages, or of these,
                                      have now; --dry-run says which versions change
  remove [--json] [--profile=DIR] <name>...
                                      uninstall packages; `clean` frees the space once
                                      they can't come back
  installed [--json] [--all] [--profile=DIR]
                                      list what is installed, or with --all every
                                      generation: the state after each change
  undo [--json] [--to=N] [--profile=DIR]
                                      take back the last install or remove, or go to
                                      generation N
  drv add --store-root=DIR [--dry-run] [--json] <file.json|->...
                                      write derivations to DIR, given as the JSON of
                                      `nix derivation show`; empty output paths are
                                      filled in. `rhizo build` can build them
  substitute --store-root=DIR [--dry-run] [--json] [--cache=URL] [--trusted-key=NAME:KEY]... <path>...
                                      download <path>s and their closures from a binary
                                      cache (default https://cache.nixos.org) into
                                      DIR/nix/store, checking signatures and NAR hashes;
                                      --dry-run prints the plan and its ID without
                                      fetching. --plan=ID does nothing unless the plan is
                                      still that one, here and for build.
  build --store-root=DIR [--dry-run] [--json] [--rebuild] [--jobs=N] [--cache=URL] [--trusted-key=...]... <installable>...
                                      realise installables (`nixpkgs#hello`, a flake
                                      reference, or `/nix/store/…drv^out`) in DIR:
                                      substitute what the cache has, build the rest in
                                      a sandbox. --rebuild builds the targets themselves
                                      and compares their NAR hashes with the cache's.
                                      --jobs is the number of builds at a time (default
                                      half the CPUs).
  closure [--json] [--sort=added|size|name] [query options] <installable>...
                                      list the runtime closure with each path's size
                                      and the size it adds (what would leave the
                                      closure without it)
  why [--json] [query options] <installable> <path-or-name>
                                      show a shortest reference chain from the
                                      installable to the path (or package name) and
                                      what refers to it directly; exit 1 if absent
  diff [--json] [query options] <before> <after>
                                      compare two closures by package name: added,
                                      removed, changed versions, and size changes
                                      query options: --store-root=DIR, --offline (no
                                      cache), --cache=URL, --trusted-key=NAME:KEY;
                                      metadata comes from DIR, the host store, then
                                      the cache; nothing but narinfos is downloaded
  sbom [--json] [query options] <installable>...
                                      print what the runtime closure consists of, with
                                      versions, sources and patches, as a CycloneDX
                                      document. Package URLs need the index of nixpkgs.
  rebuilds [--json] <installable>... <path-or-name>
                                      list the derivations that build again if the path
                                      (or package name) changes, among those needed to
                                      build the installables; exit 1 if it isn't used
  index [--json] [--refresh] [--files] [--system=SYSTEM] [--jobs=N] [--cache=URL] [<flake>]
                                      evaluate every package of a flake (default
                                      nixpkgs) once and keep its output paths, so that
                                      lookup, search, closure, why and diff need no
                                      evaluation. --files also gets the lists of files
                                      that the cache has, for provides
  lookup [--json] [--system=SYSTEM] <flake> <attr-or-store-path>...
                                      print the output paths of attributes, or the
                                      attributes a store path comes from, using only
                                      the index; exit 1 if any has no answer
  search [--json] [--flake=FLAKE] [--system=SYSTEM] [--most=N] <word>...
                                      find the packages (default: of nixpkgs) that have
                                      all words in their name, main program or
                                      description, best ones first, using only the index;
                                      exit 1 if there are none. --most is how many to
                                      print (default 20)
  provides [--json] [--flake=FLAKE] [--system=SYSTEM] [--most=N] <file>...
                                      find the packages that have a program, library,
                                      header, pkg-config or CMake file of that name, such
                                      as `rg` or `include/zlib.h`; exit 1 if none has it.
                                      Not in it are the packages of large sets such as
                                      python3Packages
  check [--json] [--fix] [--nixpkgs=FLAKE] [--as=TYPE] <file.nix>...
                                      check the types in the `#:` comments of Nix files,
                                      and names, against a nixpkgs (default: the one that
                                      a file is in, or that the nearest flake.lock has,
                                      or else nixpkgs);
                                      --as is the type of files that don't declare one
                                      (default Flake for flake.nix, and for package.nix
                                      Package, what callPackage takes; PythonPackage is
                                      one for python3Packages.callPackage); --fix corrects
                                      misspelt names in the files, where it is clear what
                                      was meant. Exit 1 if there are errors left, which
                                      are surely wrong; hints may be right
  module rdeps [--json] [--nixpkgs=FLAKE] <option> [<path>...]
                                      list the modules and tests of NixOS that set or read
                                      an option such as services.redis, or one below it,
                                      without evaluating them. Looks in the nixpkgs around
                                      the current directory, or else in the one that `check`
                                      would take, or only in the files and directories
                                      given; exit 1 if none has it
  module list [--json] [--unmaintained] [--untested] [--unused] [--errors] [--hints]
        [--nixpkgs=FLAKE]
                                      list the modules of NixOS: their options, whether they
                                      have a maintainer, what uses and tests them, and the
                                      errors that `check` finds in them. With filters, only
                                      those that fit all of them:
                                      --unmaintained: it has no maintainer
                                      --untested: no test of NixOS sets or reads its options
                                      --unused: no other module does, or only modules that
                                        fit these filters as well
                                      --errors: `check` finds errors in it. This comes last,
                                        so it doesn't change what counts as unused
                                      --hints isn't a filter: it shows the hints of `check`
                                      too, and --errors then also means modules with hints.
                                      `check` misses some errors, such as a package that is
                                      gone but is named through mkPackageOption. --untested and --unused leave
                                      out modules without options: nobody can tell for those.
                                      This is a list, not a check: errors don't change the
                                      exit code
  eval [--json] [--impure] [--system=SYSTEM] <flake>[#<attr>]
  eval [--json] [--system=SYSTEM] --file=FILE|--expr=NIX [<attr>]
                                      evaluate Nix with rhizo's own evaluator and print
                                      the value. Nothing is built or written to a store.
                                      <attr> of a flake is looked for in its packages
                                      first, as `nix eval` does
  flake inputs [--json] [<dir>|<flake.lock>]
                                      list a flake's locked inputs from its flake.lock
                                      (default ./flake.lock): what each resolves to,
                                      `follows` included, and sources locked at more
                                      than one version; nothing is fetched
  flake follows [--json] [<dir>|<flake.lock>]
                                      list the inputs of inputs that aren't what the flakes
                                      that have them were locked with, because of `follows`
                                      or another reference, and how much newer or older
                                      they are; downloads the flakes to see their flake.lock
  flake lock [--json] [--check] [--update=INPUT]... [--update-all] [<flake>]
                                      bring the flake.lock of a flake on this computer up
                                      to date (default: the one here), as `nix flake lock`
                                      does. --update also locks an input again that did
                                      not change in flake.nix (`a/b` is the input b of a).
                                      --check changes nothing, and exits with 1 if the
                                      file is not up to date
  clean [--json] [--dry-run] [--older-than=DAYS] [--profile=DIR]
                                      remove sources, indexes and builds for evaluations
                                      from rhizo's own cache that weren't used for some
                                      time (default 30 days), and what was installed but
                                      is no longer. Not what `build` and `substitute` put
                                      into a store root
  schema                              print the JSON Schema of what every command prints
                                      with --json
  lsp [--nixpkgs=FLAKE]               serve editors, over the Language Server Protocol on
                                      stdin and stdout: the errors of `check`, types, and
                                      the names that could be somewhere
  mcp [--read-only] [--store-root=DIR] [--profile=DIR] [--cache=URL] [--trusted-key=NAME:KEY]...
                                      serve these commands as tools for agents, over the
                                      Model Context Protocol on stdin and stdout.
                                      --read-only leaves out build, install, index, …;
                                      callers cannot change the other options if given
  help                                show this message

exit codes: 0 success, 1 a check or operation failed, 2 usage or input error
";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match run(&args) {
        Ok(code) => code,
        Err(msg) => {
            if args.contains(&"--json") {
                // Without the usage text that follows some messages.
                let msg = json_str(msg.split("\n\n").next().unwrap_or(&msg));
                outln!(r#"{{"error":{{"code":"cli.input","message":{msg}}}}}"#);
            } else {
                eprintln!("rhizo: {msg}");
            }
            ExitCode::from(2)
        }
    }
}

/// Options and positional arguments. `known` lists the accepted options;
/// a trailing `=` (as in `--cache=`) means the option takes a value.
pub(crate) struct Opts<'a> {
    opts: Vec<(&'a str, Option<&'a str>)>,
    args: Vec<&'a str>,
}

impl<'a> Opts<'a> {
    fn parse(args: &[&'a str], known: &[&str]) -> Result<Self, String> {
        let mut o = Opts { opts: Vec::new(), args: Vec::new() };
        for &a in args {
            if !a.starts_with("--") {
                o.args.push(a);
                continue;
            }
            let (name, value) = match a.split_once('=') {
                Some((n, v)) => (n, Some(v)),
                None => (a, None),
            };
            let takes_value = known.iter().any(|k| k.strip_suffix('=') == Some(name));
            match (value, takes_value, known.contains(&name)) {
                (None, false, true) | (Some(_), true, _) => o.opts.push((name, value)),
                (None, true, _) => return Err(format!("option {name} needs a value: {name}=...")),
                _ => return Err(format!("unknown option {a}\n\n{USAGE}")),
            }
        }
        Ok(o)
    }

    pub(crate) fn has(&self, name: &str) -> bool {
        self.opts.iter().any(|(n, _)| *n == name)
    }

    pub(crate) fn value(&self, name: &str) -> Option<&'a str> {
        self.opts.iter().rev().find(|(n, _)| *n == name).and_then(|(_, v)| *v)
    }

    /// The value of an option that takes a positive number.
    pub(crate) fn count(&self, name: &str) -> Result<Option<usize>, String> {
        let Some(v) = self.value(name) else { return Ok(None) };
        match v.parse() {
            Ok(n) if n > 0 => Ok(Some(n)),
            _ => Err(format!("{name} must be a positive number, not {v:?}")),
        }
    }

    pub(crate) fn values(&self, name: &str) -> Vec<&'a str> {
        self.opts.iter().filter(|(n, _)| *n == name).filter_map(|(_, v)| *v).collect()
    }
}

fn run(args: &[&str]) -> Result<ExitCode, String> {
    match args {
        [] | ["help" | "--help" | "-h", ..] => {
            out!("{USAGE}");
            Ok(ExitCode::SUCCESS)
        }
        ["mcp", rest @ ..] => {
            let o = Opts::parse(
                rest,
                &["--read-only", "--store-root=", "--profile=", "--cache=", "--trusted-key="],
            )?;
            if let Some(a) = o.args.first() {
                return Err(format!("mcp: unexpected argument {a:?}\n\n{USAGE}"));
            }
            let fixed =
                |n: &'static str| o.values(&format!("--{n}")).into_iter().map(move |v| (n, v.to_owned()));
            mcp::serve(&mcp::Policy {
                read_only: o.has("--read-only"),
                fixed: mcp::Policy::OPTIONS.into_iter().flat_map(fixed).collect(),
            })
        }
        ["schema"] => {
            out!("{}", include_str!("schema.json"));
            Ok(ExitCode::SUCCESS)
        }
        ["nar", "dump", path] => {
            let mut out = io::BufWriter::new(io::stdout().lock());
            nar::dump(Path::new(path), &mut out).map_err(|e| format!("{path}: {e}"))?;
            out.flush().map_err(|e| e.to_string())?;
            Ok(ExitCode::SUCCESS)
        }
        ["nar", "hash", rest @ ..] => {
            let o = Opts::parse(rest, &["--json"])?;
            let (json, paths) = (o.has("--json"), o.args);
            if paths.is_empty() {
                return Err(format!("nar hash: expected a path\n\n{USAGE}"));
            }
            for p in paths {
                let (h, size) = nar::hash_path(Path::new(p)).map_err(|e| format!("{p}: {e}"))?;
                let h = format!("sha256:{}", nixbase32::encode(&h));
                if json {
                    outln!(r#"{{"path":{},"narHash":"{h}","narSize":{size}}}"#, json_str(p));
                } else {
                    outln!("{h}  {size}  {p}");
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        ["drv", "add", rest @ ..] => {
            build::drv_add(&Opts::parse(rest, &["--json", "--dry-run", "--store-root="])?)
        }
        ["drv", "check", rest @ ..] => {
            let o = Opts::parse(rest, &["--json", "--closure"])?;
            if o.args.is_empty() {
                return Err(format!("drv check: expected a .drv path\n\n{USAGE}"));
            }
            drv_check(&o.args, o.has("--json"), o.has("--closure"))
        }
        ["build", rest @ ..] => {
            let o = Opts::parse(
                rest,
                &[
                    "--json",
                    "--dry-run",
                    "--plan=",
                    "--rebuild",
                    "--jobs=",
                    "--store-root=",
                    "--cache=",
                    "--trusted-key=",
                ],
            )?;
            build::run(&o)
        }
        [command @ ("install" | "upgrade"), rest @ ..] => {
            let options =
                ["--json", "--dry-run", "--plan=", "--jobs=", "--profile=", "--cache=", "--trusted-key="];
            let o = Opts::parse(rest, &options)?;
            if *command == "install" { profile::install(&o) } else { profile::upgrade(&o) }
        }
        ["remove", rest @ ..] => profile::remove(&Opts::parse(rest, &["--json", "--profile="])?),
        ["undo", rest @ ..] => profile::undo(&Opts::parse(rest, &["--json", "--to=", "--profile="])?),
        ["installed", rest @ ..] => {
            profile::installed(&Opts::parse(rest, &["--json", "--all", "--profile="])?)
        }
        [command @ ("run" | "shell" | "develop"), rest @ ..] => {
            // What is after `--` is for the program.
            let end = rest.iter().position(|a| *a == "--").unwrap_or(rest.len());
            let args = rest.get(end + 1..).unwrap_or_default();
            let o = Opts::parse(&rest[..end], &["--store-root=", "--cache=", "--trusted-key="])?;
            match *command {
                "run" => run::run(&o, args),
                "shell" => run::shell(&o, args),
                _ => run::develop(&o, args),
            }
        }
        ["check", rest @ ..] => check::run(&Opts::parse(rest, &["--json", "--fix", "--nixpkgs=", "--as="])?),
        ["module", "list", rest @ ..] => {
            let options =
                ["--json", "--unmaintained", "--untested", "--unused", "--errors", "--hints", "--nixpkgs="];
            module_list::run(&Opts::parse(rest, &options)?)
        }
        ["module", "rdeps", rest @ ..] => module::rdeps(&Opts::parse(rest, &["--json", "--nixpkgs="])?),
        ["eval", rest @ ..] => {
            eval::run(&Opts::parse(rest, &["--json", "--impure", "--system=", "--file=", "--expr="])?)
        }
        ["flake", "inputs", rest @ ..] => flake::inputs(&Opts::parse(rest, &["--json"])?),
        ["flake", "follows", rest @ ..] => follows::follows(&Opts::parse(rest, &["--json"])?),
        ["flake", "lock", rest @ ..] => {
            flake::lock(&Opts::parse(rest, &["--json", "--check", "--update=", "--update-all"])?)
        }
        ["index", rest @ ..] => {
            let options = ["--json", "--refresh", "--files", "--system=", "--jobs=", "--cache="];
            index::build(&Opts::parse(rest, &options)?)
        }
        ["provides", rest @ ..] => {
            index::provides(&Opts::parse(rest, &["--json", "--flake=", "--system=", "--most="])?)
        }
        ["clean", rest @ ..] => {
            clean::run(&Opts::parse(rest, &["--json", "--dry-run", "--older-than=", "--profile="])?)
        }
        ["index-worker"] => index::worker(),
        ["lsp", rest @ ..] => lsp::run(&Opts::parse(rest, &["--nixpkgs=", "--stdio"])?),
        ["search", rest @ ..] => {
            index::search(&Opts::parse(rest, &["--json", "--flake=", "--system=", "--most="])?)
        }
        ["lookup", rest @ ..] => index::lookup(&Opts::parse(rest, &["--json", "--system="])?),
        ["closure", rest @ ..] => query::closure(&Opts::parse(rest, query::OPTIONS)?),
        ["why", rest @ ..] => query::why(&Opts::parse(rest, query::OPTIONS)?),
        ["sbom", rest @ ..] => sbom::sbom(&Opts::parse(rest, query::OPTIONS)?),
        ["rebuilds", rest @ ..] => query::rebuilds(&Opts::parse(rest, &["--json"])?),
        ["diff", rest @ ..] => query::diff(&Opts::parse(rest, query::OPTIONS)?),
        ["substitute", rest @ ..] => {
            let o = Opts::parse(
                rest,
                &["--json", "--dry-run", "--plan=", "--store-root=", "--cache=", "--trusted-key="],
            )?;
            substitute(&o)
        }
        _ => Err(format!("unknown command\n\n{USAGE}")),
    }
}

fn drv_check(drvs: &[&str], json: bool, closure: bool) -> Result<ExitCode, String> {
    let mut checker = Checker::default();
    let results: Vec<_> =
        drvs.iter()
            .flat_map(|d| {
                if closure { checker.check_closure(d) } else { vec![(d.to_string(), checker.check(d))] }
            })
            .collect();
    let (mut ok, mut failed, mut errors) = (0, 0, 0);
    for (path, r) in &results {
        match r {
            Ok(c) if c.ok() => ok += 1,
            Ok(_) => failed += 1,
            Err(_) => errors += 1,
        }
        if json {
            outln!("{}", check_json(path, r));
        } else {
            match r {
                Ok(c) if c.ok() => {}
                Ok(c) => outln!("MISMATCH {path}\n{}", mismatch_details(c)),
                Err(e) => outln!("ERROR    {path}: {e}"),
            }
        }
    }
    if json {
        outln!(r#"{{"summary":{{"ok":{ok},"mismatch":{failed},"error":{errors}}}}}"#);
    } else {
        outln!("{ok} ok, {failed} mismatched, {errors} errors ({} derivations)", results.len());
    }
    Ok(if failed + errors == 0 { ExitCode::SUCCESS } else { ExitCode::from(1) })
}

/// The cache from `--cache=` and the keys from `--trusted-key=`, defaulting
/// to cache.nixos.org and its key.
pub(crate) fn cache_and_keys(o: &Opts) -> Result<(BinaryCache, Vec<PublicKey>), String> {
    let mut specs = o.values("--trusted-key");
    if specs.is_empty() {
        specs.push(keys::CACHE_NIXOS_ORG_KEY);
    }
    let keys =
        specs.iter().map(|k| PublicKey::parse(k).map_err(|e| e.to_string())).collect::<Result<_, _>>()?;
    let url = o.value("--cache").unwrap_or(rhizo_cache::CACHE_NIXOS_ORG);
    Ok((BinaryCache::with_client(url, rhizo_build::resolve::client()), keys))
}

fn substitute(o: &Opts) -> Result<ExitCode, String> {
    let json = o.has("--json");
    let root = o.value("--store-root").ok_or(
        "substitute: --store-root=DIR is required (rhizo cannot write /nix/store until it has its own daemon)",
    )?;
    if o.args.is_empty() {
        return Err(format!("substitute: expected a store path\n\n{USAGE}"));
    }
    let paths = o
        .args
        .iter()
        .map(|p| StorePath::parse(p).map_err(|e| e.to_string()))
        .collect::<Result<Vec<_>, _>>()?;
    let (cache, keys) = cache_and_keys(o)?;
    let store = StoreRoot::new(root);

    let fail = |e: CacheError| {
        if json {
            outln!(r#"{{"error":{{"code":"{}","message":{}}}}}"#, e.code(), json_str(&e.to_string()));
        } else {
            eprintln!("rhizo: {e}");
        }
        Ok(ExitCode::from(1))
    };

    let plan = match substitute::plan(&cache, &keys, &store, &paths) {
        Ok(p) => p,
        Err(e) => return fail(e),
    };
    let steps = plan
        .fetch
        .iter()
        .map(|p| format!("substitute {} {}", p.info.store_path, nixbase32::encode(&p.info.nar_hash)));
    let id = plan::id(root, steps.collect());
    let mib = |n: u64| n as f64 / (1024.0 * 1024.0);
    if json {
        let fetch: Vec<String> = plan
            .fetch
            .iter()
            .map(|p| {
                let signers: Vec<String> = p.signers.iter().map(|s| json_str(s)).collect();
                format!(
                    r#"{{"path":{},"narSize":{},"fileSize":{},"signers":[{}]}}"#,
                    json_str(&p.info.store_path.to_string()),
                    p.info.nar_size,
                    p.info.file_size.map_or("null".into(), |n| n.to_string()),
                    signers.join(",")
                )
            })
            .collect();
        let present: Vec<String> = plan.present.iter().map(|p| json_str(&p.to_string())).collect();
        outln!(
            r#"{{"plan":{{"id":"{id}","fetch":[{}],"present":[{}],"downloadSize":{},"narSize":{}}}}}"#,
            fetch.join(","),
            present.join(","),
            plan.download_size().map_or("null".into(), |n| n.to_string()),
            plan.nar_size()
        );
    } else {
        let dl = plan.download_size().map_or("unknown size".into(), |n| format!("{:.1} MiB", mib(n)));
        outln!(
            "will fetch {} paths ({dl} to download, {:.1} MiB unpacked); {} already present",
            plan.fetch.len(),
            mib(plan.nar_size()),
            plan.present.len()
        );
        for p in &plan.fetch {
            outln!("  {}", p.info.store_path);
        }
        outln!("  apply exactly this with --plan={id}");
    }
    if !plan::is_approved(o, &id) {
        return Ok(ExitCode::from(1));
    }
    if o.has("--dry-run") {
        return Ok(ExitCode::SUCCESS);
    }

    let result = substitute::apply(&cache, &store, &plan, |ev| match ev {
        Event::Fetching { path, file_size } if json => outln!(
            r#"{{"event":"fetching","path":{},"fileSize":{}}}"#,
            json_str(&path.to_string()),
            file_size.map_or("null".into(), |n| n.to_string())
        ),
        Event::Fetching { .. } => {}
        Event::Valid { path, nar_size } if json => {
            outln!(r#"{{"event":"valid","path":{},"narSize":{nar_size}}}"#, json_str(&path.to_string()))
        }
        Event::Valid { path, .. } => outln!("fetched {path}"),
    });
    match result {
        Ok(()) => {
            if json {
                outln!(r#"{{"done":{{"fetched":{}}}}}"#, plan.fetch.len());
            }
            Ok(ExitCode::SUCCESS)
        }
        Err(e) => fail(e),
    }
}

fn mismatch_details(c: &DrvCheck) -> String {
    let mut s = String::new();
    if !c.roundtrip {
        s.push_str("  ATerm does not round-trip\n");
    }
    if c.computed_drv_path != c.drv_path {
        s.push_str(&format!("  drv path computed as {}\n", c.computed_drv_path));
    }
    for (o, (want, got)) in &c.outputs {
        if want != got {
            s.push_str(&format!("  output {o}: recorded {want}, computed {got}\n"));
        }
    }
    s
}

fn check_json(path: &str, r: &Result<DrvCheck, rhizo_core::DrvError>) -> String {
    match r {
        Ok(c) => {
            let outs: Vec<String> = c
                .outputs
                .iter()
                .map(|(o, (want, got))| {
                    format!(
                        r#"{}:{{"recorded":{},"computed":{}}}"#,
                        json_str(o),
                        json_str(want),
                        json_str(got)
                    )
                })
                .collect();
            format!(
                r#"{{"drv":{},"ok":{},"roundtrip":{},"computedDrvPath":{},"outputs":{{{}}}}}"#,
                json_str(path),
                c.ok(),
                c.roundtrip,
                json_str(&c.computed_drv_path),
                outs.join(",")
            )
        }
        Err(e) => format!(
            r#"{{"drv":{},"ok":false,"error":{{"code":"{}","message":{}}}}}"#,
            json_str(path),
            e.code(),
            json_str(&e.to_string())
        ),
    }
}

pub(crate) fn json_str(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 2);
    o.push('"');
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\t' => o.push_str("\\t"),
            c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

/// Called when writing to stdout fails. A closed pipe means the reader has
/// all it wants, so that is a success; anything else is reported.
pub(crate) fn stdout_failed(e: io::Error) -> ! {
    if e.kind() == io::ErrorKind::BrokenPipe {
        std::process::exit(0);
    }
    eprintln!("rhizo: cannot write to stdout: {e}");
    std::process::exit(1);
}
