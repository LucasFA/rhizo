//! `rhizo eval`: the value of a flake's attribute, a file or an expression,
//! from rhizo's own evaluator.

use std::process::ExitCode;
use std::sync::Arc;

use rhizo_build::index::parse_attr;
use rhizo_build::{BuildError, source};
use rhizo_eval::{Error, Eval, Options, Source, Value};

use crate::query::fail;
use crate::{Opts, USAGE, json_str};

/// What to evaluate.
enum What {
    File(String),
    Expr(String),
    Flake(source::Flake),
}

/// The value printed, and the derivation if it is one.
struct Found {
    text: String,
    drv: Option<String>,
}

pub fn run(o: &Opts) -> Result<ExitCode, String> {
    let (json, usage) = (o.has("--json"), |what: &str| format!("eval: {what}\n\n{USAGE}"));
    let mut options = Options { pure: !o.has("--impure"), ..Options::default() };
    if let Some(system) = o.value("--system") {
        options.system = system.to_owned();
    }
    let system = options.system.clone();
    options.fetch = Some(Arc::new(|locked| {
        source::directory().and_then(|dir| source::fetch(locked, &dir)).map_err(|e| e.to_string())
    }));

    let (what, attr) = match (o.value("--file"), o.value("--expr"), &o.args[..]) {
        (Some(file), None, attr @ ([] | [_])) => (Ok(What::File(file.to_owned())), attr.first().copied()),
        (None, Some(expr), attr @ ([] | [_])) => (Ok(What::Expr(expr.to_owned())), attr.first().copied()),
        (None, None, [flake]) => {
            let (flake, attr) = flake.split_once('#').unwrap_or((flake, ""));
            let find = |dir: std::path::PathBuf| source::find(flake, &dir);
            (source::directory().and_then(find).map(What::Flake), Some(attr))
        }
        (Some(_), Some(_), _) => return Err(usage("--file and --expr exclude each other")),
        _ => return Err(usage("expected one flake reference, or --file or --expr and perhaps an attribute")),
    };
    let what = match what {
        Ok(what) => what,
        Err(e) => return fail(e, json),
    };
    let attr = attr.unwrap_or_default();
    let is_exact = attr.starts_with('.') || !matches!(what, What::Flake(_));
    let attr = attr.strip_prefix('.').unwrap_or(attr);
    let path = if attr.is_empty() { Some(Vec::new()) } else { parse_attr(attr) };
    let path = path.ok_or_else(|| usage(&format!("{attr:?} is not an attribute path")))?;
    // As with Nix, only flakes are pure by default.
    options.pure &= matches!(what, What::Flake(_));

    let result = rhizo_eval::run(options, |eval| {
        let found = value(eval, &what).and_then(|root| {
            let v = if is_exact {
                eval.select_path(&root, &path)?.ok_or_else(|| missing(&path.join(".")))
            } else {
                in_flake(eval, &root, &path, &system)
            };
            let v = v?;
            let drv = eval.derivation_path(&v)?;
            let text = if json { eval.to_json_text(&v)? } else { eval.present(&v)? };
            Ok(Found { text, drv })
        });
        found.map_err(|e| (e.code, eval.explain(&e)))
    });
    match result {
        Ok(found) if json => {
            let drv = found.drv.map_or(String::new(), |drv| format!(r#","drvPath":{}"#, json_str(&drv)));
            outln!(r#"{{"value":{}{drv}}}"#, found.text);
            Ok(ExitCode::SUCCESS)
        }
        Ok(found) => {
            outln!("{}", found.text);
            Ok(ExitCode::SUCCESS)
        }
        Err((code, message)) => fail(BuildError::Eval { code, message }, json),
    }
}

fn value(eval: &Eval, what: &What) -> Result<Value, Box<Error>> {
    let here = || std::env::current_dir().map(|d| d.display().to_string()).unwrap_or("/".into());
    match what {
        What::File(file) => eval.auto_call(&eval.import(&rhizo_eval::absolute(file, &here()))?),
        What::Expr(expr) => eval.auto_call(&eval.eval_str(expr, &here())?),
        What::Flake(flake) => {
            let source = Source {
                store_path: flake.store_path.clone(),
                path: flake.path.clone(),
                locked: flake.locked.clone(),
            };
            let lock = flake.path.join(&flake.dir).join("flake.lock");
            let lock = match std::fs::read_to_string(&lock) {
                Ok(text) => Some(text),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => return Err(Error::new(format!("{}: {e}", lock.display()))),
            };
            eval.flake(&source, &flake.dir, lock.as_deref())
        }
    }
}

fn missing(attr: &str) -> Box<Error> {
    Error::with_code("eval.no-attribute", format!("there is no attribute '{attr}'"))
}

/// Where `nix eval` looks for an attribute of a flake.
fn in_flake(eval: &Eval, flake: &Value, path: &[String], system: &str) -> Result<Value, Box<Error>> {
    let mut places: Vec<Vec<&str>> = Vec::new();
    let path: Vec<&str> = path.iter().map(String::as_str).collect();
    if path.is_empty() {
        places.extend([vec!["packages", system, "default"], vec!["defaultPackage", system]]);
    } else {
        for set in ["packages", "legacyPackages"] {
            places.push([&[set, system], &path[..]].concat());
        }
        places.push(path);
    }
    let outputs = eval.select_path(flake, &["outputs"])?.expect("a flake has them");
    for place in &places {
        if let Some(v) = eval.select_path(&outputs, place)? {
            return Ok(v);
        }
    }
    let places: Vec<_> = places.iter().map(|place| place.join(".")).collect();
    Err(missing(&places.join("' or '")))
}
