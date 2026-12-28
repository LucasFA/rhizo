//! `rhizo eval`: the value of a flake's attribute, a file or an expression,
//! from rhizo's own evaluator.

use std::process::ExitCode;

use rhizo_build::index::parse_attr;
use rhizo_build::{BuildError, import, installable, source};
use rhizo_eval::{Error, Eval, Options, Value};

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
    options.fetch = installable::fetcher();
    options.build = import::by_default();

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
                eval.select_path(&root, &path)?.ok_or_else(|| installable::missing(&path.join(".")))
            } else {
                installable::in_flake(eval, &root, &path, &system)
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
        What::Flake(flake) => installable::flake_value(eval, flake),
    }
}
