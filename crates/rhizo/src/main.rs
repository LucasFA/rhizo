//! `rhizo`: the command-line interface.
//!
//! Every command prints human-readable text by default and newline-delimited
//! JSON with `--json`. Exit codes: 0 success, 1 a check failed, 2 usage or
//! input error.

use std::io::{self, Write};
use std::path::Path;
use std::process::ExitCode;

use rhizo_core::store::{Checker, DrvCheck};
use rhizo_core::{nar, nixbase32};

const USAGE: &str = "\
usage: rhizo <command> [options]

commands:
  nar dump <path>                     write the NAR serialization of <path> to stdout
  nar hash [--json] <path>...         print the NAR hash and size of each <path>
  drv check [--closure] [--json] <drv>...
                                      check that rhizo computes the same .drv and
                                      output paths as Nix recorded; with --closure,
                                      also every derivation the given ones depend on
  help                                show this message
";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match run(&args) {
        Ok(code) => code,
        Err(msg) => {
            eprintln!("rhizo: {msg}");
            ExitCode::from(2)
        }
    }
}

/// Splits `--flag` options from positional arguments.
fn flags<'a>(args: &[&'a str], known: &[&str]) -> Result<(Vec<&'a str>, Vec<&'a str>), String> {
    let (f, p): (Vec<&str>, Vec<&str>) = args.iter().partition(|a| a.starts_with("--"));
    if let Some(bad) = f.iter().find(|a| !known.contains(a)) {
        return Err(format!("unknown option {bad}\n\n{USAGE}"));
    }
    Ok((f, p))
}

fn run(args: &[&str]) -> Result<ExitCode, String> {
    match args {
        [] | ["help" | "--help" | "-h", ..] => {
            print!("{USAGE}");
            Ok(ExitCode::SUCCESS)
        }
        ["nar", "dump", path] => {
            let mut out = io::BufWriter::new(io::stdout().lock());
            nar::dump(Path::new(path), &mut out).map_err(|e| format!("{path}: {e}"))?;
            out.flush().map_err(|e| e.to_string())?;
            Ok(ExitCode::SUCCESS)
        }
        ["nar", "hash", rest @ ..] => {
            let (f, paths) = flags(rest, &["--json"])?;
            let json = f.contains(&"--json");
            if paths.is_empty() {
                return Err(format!("nar hash: expected a path\n\n{USAGE}"));
            }
            for p in paths {
                let (h, size) = nar::hash_path(Path::new(p)).map_err(|e| format!("{p}: {e}"))?;
                let h = format!("sha256:{}", nixbase32::encode(&h));
                if json {
                    println!(r#"{{"path":{},"narHash":"{h}","narSize":{size}}}"#, json_str(p));
                } else {
                    println!("{h}  {size}  {p}");
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        ["drv", "check", rest @ ..] => {
            let (f, drvs) = flags(rest, &["--json", "--closure"])?;
            if drvs.is_empty() {
                return Err(format!("drv check: expected a .drv path\n\n{USAGE}"));
            }
            drv_check(&drvs, f.contains(&"--json"), f.contains(&"--closure"))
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
            println!("{}", check_json(path, r));
        } else {
            match r {
                Ok(c) if c.ok() => {}
                Ok(c) => println!("MISMATCH {path}\n{}", mismatch_details(c)),
                Err(e) => println!("ERROR    {path}: {e}"),
            }
        }
    }
    if json {
        println!(r#"{{"summary":{{"ok":{ok},"mismatch":{failed},"error":{errors}}}}}"#);
    } else {
        println!("{ok} ok, {failed} mismatched, {errors} errors ({} derivations)", results.len());
    }
    Ok(if failed + errors == 0 { ExitCode::SUCCESS } else { ExitCode::from(1) })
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

fn json_str(s: &str) -> String {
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
