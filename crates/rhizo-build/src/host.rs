//! Everything rhizo still delegates to the host's Nix (D3: delegate first,
//! replace later): evaluating installables, reading the sandbox shell
//! setting, and the metadata of paths in the host store.
//!
//! Each function shells out to `nix` or `nix-store`. Replacing this module
//! with our own evaluator (M6) and store database (M7) is the plan.

use std::collections::BTreeSet;
use std::io::{self, Read};
use std::path::Path;
use std::process::Command;

use rhizo_core::flake_ref::Attrs;
use rhizo_core::json::{self, Json};
use rhizo_core::narinfo::NarInfo;
use rhizo_core::{StorePath, base64, nar};

use crate::BuildError;

fn run(cmd: &str, args: &[&str]) -> Result<String, BuildError> {
    let out = Command::new(cmd)
        .args(args)
        .output()
        .map_err(|e| BuildError::Host(format!("cannot run {cmd}: {e}")))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(BuildError::Host(format!("{cmd} {}: {}", args.join(" "), err.trim())));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// A derivation and the outputs wanted from it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub drv_path: StorePath,
    /// Empty means every output.
    pub outputs: BTreeSet<String>,
}

/// A Nix function: the outputs that Nix installs of a derivation when none are
/// named. Of `openssl.dev` that is `dev`, though its `meta` is that of all of
/// `openssl`.
pub(crate) const DEFAULT_OUTPUTS: &str = r#"(d: let
    names = if d ? outputSpecified
      then (if d.outputSpecified && d ? outputName then [ d.outputName ] else [ ])
      else d.meta.outputsToInstall or [ ];
  in if names == [ ] then [ "out" ] else names)"#;

/// Resolves an installable: a flake reference like `nixpkgs#hello`, or a
/// `.drv` path, optionally followed by `^out,dev` (or `^*`).
///
/// Flake references are evaluated by `nix eval`, which also writes the
/// `.drv` files into the host store, where rhizo reads them. Without `^`,
/// the outputs are `meta.outputsToInstall`, or the attribute's own output,
/// as `nix build` chooses.
pub fn resolve(installable: &str) -> Result<Target, BuildError> {
    let (inst, outs) = match installable.rsplit_once('^') {
        Some((i, "*")) => (i, Some(BTreeSet::new())),
        Some((i, o)) => (i, Some(o.split(',').map(str::to_owned).collect())),
        None => (installable, None),
    };
    if inst.starts_with('/') {
        let drv_path = StorePath::parse(inst).map_err(|e| BuildError::Usage(e.to_string()))?;
        if drv_path.drv_name().is_none() {
            return Err(BuildError::Usage(format!("{inst} is not a .drv path")));
        }
        return Ok(Target { drv_path, outputs: outs.unwrap_or_default() });
    }
    let apply = format!(r#"d: d.drvPath + " " + builtins.concatStringsSep "," ({DEFAULT_OUTPUTS} d)"#);
    let out = run("nix", &["eval", "--raw", "--apply", &apply, inst])?;
    let (drv, default_outs) = out
        .split_once(' ')
        .ok_or_else(|| BuildError::Host(format!("unexpected output from nix eval: {out:?}")))?;
    let drv_path = StorePath::parse(drv).map_err(|e| BuildError::Host(e.to_string()))?;
    let outputs = outs.unwrap_or_else(|| default_outs.split(',').map(str::to_owned).collect());
    Ok(Target { drv_path, outputs })
}

/// A flake reference resolved to one exact source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockedFlake {
    /// The locked reference, which always means the same source.
    pub url: String,
    /// Nix's evaluation cache key for the flake: a hash over its source and
    /// all its locked inputs.
    pub fingerprint: String,
    /// The Git revision, for sources that have one.
    pub rev: Option<String>,
}

/// Resolves a flake reference (`nixpkgs`, `github:…`, a directory).
pub fn lock_flake(flake_ref: &str) -> Result<LockedFlake, BuildError> {
    let out = run("nix", &["flake", "metadata", "--json", "--", flake_ref])?;
    let json = json::parse(&out).map_err(|e| BuildError::Host(format!("nix flake metadata: {e}")))?;
    let field = |k: &str| json.get(k).and_then(Json::as_str).map(str::to_owned);
    match (field("url"), field("fingerprint")) {
        (Some(url), Some(fingerprint)) => Ok(LockedFlake { url, fingerprint, rev: field("revision") }),
        _ => Err(BuildError::Host(format!("{flake_ref} cannot be locked (uncommitted changes?)"))),
    }
}

/// Gets the source of a flake, and gives its store path and locked reference.
pub fn flake_source(flake_ref: &str) -> Result<(String, Attrs), BuildError> {
    let out = run("nix", &["flake", "metadata", "--json", "--", flake_ref])?;
    let json = json::parse(&out).map_err(|e| BuildError::Host(format!("nix flake metadata: {e}")))?;
    let path = json.get("path").and_then(Json::as_str);
    match (path, json.get("locked").and_then(Json::as_object)) {
        (Some(path), Some(locked)) => Ok((path.to_owned(), locked.clone())),
        _ => Err(BuildError::Host(format!("nix flake metadata says nothing of the source of {flake_ref}"))),
    }
}

/// The system Nix builds for by default, such as `x86_64-linux`.
pub fn system() -> Result<String, BuildError> {
    run("nix", &["config", "show", "system"])
}

/// What evaluating an expression came to.
pub enum Eval {
    Value(Json),
    /// Nix reported an evaluation error; this is its message.
    Failed(String),
}

/// Evaluates an expression to JSON in pure mode, without writing `.drv`
/// files and without building anything (no import from derivation). It is an
/// error, not [`Eval::Failed`], if `nix` cannot run or is killed.
pub fn eval(expr: &str) -> Result<Eval, BuildError> {
    let out = Command::new("nix")
        .args(["eval", "--json", "--read-only", "--option", "allow-import-from-derivation", "false"])
        .args(["--expr", expr])
        .output()
        .map_err(|e| BuildError::Host(format!("cannot run nix: {e}")))?;
    if out.status.code().is_none() {
        return Err(BuildError::Host(format!(
            "nix eval was killed ({}); if memory ran out, run fewer jobs",
            out.status
        )));
    }
    if !out.status.success() {
        // The stack trace comes first, and the actual error last.
        let err = String::from_utf8_lossy(&out.stderr);
        let why = err.rfind("error: ").map_or(&*err, |i| &err[i + "error: ".len()..]);
        return Ok(Eval::Failed(why.trim().to_owned()));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    json::parse(&text).map(Eval::Value).map_err(|e| BuildError::Host(format!("nix eval: {e}")))
}

/// What the host's Nix is configured to build, and how.
#[derive(Debug, Clone, Default)]
pub struct Settings {
    /// The file its sandbox puts at `/bin/sh` (from `sandbox-paths`), as a
    /// store path and the path within it.
    pub shell: Option<(StorePath, String)>,
    /// The systems it can build for: its own and `extra-platforms`.
    pub systems: BTreeSet<String>,
    /// What a derivation may ask for in `requiredSystemFeatures`.
    pub features: BTreeSet<String>,
}

pub fn settings() -> Result<Settings, BuildError> {
    let config = json::parse(&run("nix", &["config", "show", "--json"])?)
        .map_err(|e| BuildError::Host(format!("nix config show: {e}")))?;
    let value = |k: &str| {
        let v = config.get(k).and_then(|s| s.get("value"));
        v.ok_or_else(|| BuildError::Host(format!("nix config show: no {k}")))
    };
    let strings = |v: &Json| -> BTreeSet<String> {
        v.as_array().into_iter().flatten().filter_map(Json::as_str).map(str::to_owned).collect()
    };
    let mut systems = strings(value("extra-platforms")?);
    systems.extend(value("system")?.as_str().map(str::to_owned));
    let shell = value("sandbox-paths")?.get("/bin/sh").and_then(|s| s.get("source")?.as_str());
    let shell = shell.map(|src| {
        let rest = src
            .strip_prefix("/nix/store/")
            .ok_or_else(|| BuildError::Host(format!("sandbox shell {src} is not in the store")))?;
        let (base, sub) = rest.split_once('/').unwrap_or((rest, ""));
        let p = StorePath::from_base_name(base).map_err(|e| BuildError::Host(e.to_string()))?;
        Ok::<_, BuildError>((p, sub.to_owned()))
    });
    Ok(Settings { shell: shell.transpose()?, systems, features: strings(value("system-features")?) })
}

/// What the host store records about `path`. URL and compression are left
/// empty: the contents come from the host's `/nix/store`, not a cache.
pub fn path_info(path: &StorePath) -> Result<NarInfo, BuildError> {
    path_infos(std::slice::from_ref(path))?
        .remove(0)
        .ok_or_else(|| BuildError::Host(format!("{path} is not in the host store")))
}

/// [`path_info`] for many paths in one `nix path-info` call: `None` for a
/// path the host store doesn't have.
pub fn path_infos(paths: &[StorePath]) -> Result<Vec<Option<NarInfo>>, BuildError> {
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let mut args: Vec<String> = ["path-info", "--json", "--json-format", "1"].map(str::to_owned).to_vec();
    args.extend(paths.iter().map(|p| p.to_string()));
    let out = Command::new("nix")
        .args(&args)
        .output()
        .map_err(|e| BuildError::Host(format!("cannot run nix: {e}")))?;
    // It exits nonzero when some path is invalid, but still answers for all
    // of them (with null for the invalid ones).
    let text = String::from_utf8_lossy(&out.stdout);
    let bad = |why: String| BuildError::Host(format!("nix path-info: {why}"));
    let json = json::parse(&text).map_err(|e| {
        bad(if text.trim().is_empty() { String::from_utf8_lossy(&out.stderr).trim().to_owned() } else { e })
    })?;
    let answers = json.as_object().ok_or_else(|| bad("expected an object".into()))?;
    paths
        .iter()
        .map(|p| {
            let entry = match answers.get(&p.to_string()) {
                None | Some(Json::Null) => return Ok(None),
                Some(e) => e,
            };
            let field = |k: &str| entry.get(k).ok_or_else(|| bad(format!("{p}: no {k}")));
            let nar_hash = field("narHash")?
                .as_str()
                .and_then(parse_sri_sha256)
                .ok_or_else(|| bad(format!("{p}: unexpected narHash")))?;
            let nar_size =
                field("narSize")?.as_u64().ok_or_else(|| bad(format!("{p}: unexpected narSize")))?;
            let mut references = Vec::new();
            for r in
                field("references")?.as_array().ok_or_else(|| bad(format!("{p}: unexpected references")))?
            {
                let r = r.as_str().and_then(|r| StorePath::parse(r).ok());
                references.push(r.ok_or_else(|| bad(format!("{p}: unexpected reference")))?);
            }
            references.sort();
            Ok(Some(NarInfo {
                store_path: p.clone(),
                url: String::new(),
                compression: "none".into(),
                file_hash: None,
                file_size: None,
                nar_hash,
                nar_size,
                references,
                deriver: None,
                sigs: Vec::new(),
                ca: entry.get("ca").and_then(Json::as_str).map(str::to_owned),
            }))
        })
        .collect()
}

/// `sha256-<base64>`, as Nix prints hashes in JSON.
fn parse_sri_sha256(s: &str) -> Option<[u8; 32]> {
    base64::decode(s.strip_prefix("sha256-")?)?.try_into().ok()
}

/// Copies `info.store_path` from the host store to `dest` (which must not
/// exist), checking the NAR hash the host recorded.
pub fn copy_path(info: &NarInfo, dest: &Path) -> Result<(), BuildError> {
    let src = Path::new("/nix/store").join(info.store_path.base_name());
    let (mut rd, mut wr) = io::pipe()?;
    let dumper = std::thread::spawn(move || nar::dump(&src, &mut wr));
    let restored = nar::restore(&mut rd as &mut dyn Read, dest);
    let dumped = dumper.join().map_err(|_| BuildError::Host("NAR dump thread panicked".into()))?;
    dumped?;
    let (hash, size) = restored?;
    if hash != info.nar_hash || size != info.nar_size {
        nar::remove_tree(dest)?;
        return Err(BuildError::Host(format!(
            "{}: contents in the host store don't match its recorded NAR hash",
            info.store_path
        )));
    }
    Ok(())
}
