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

use rhizo_core::narinfo::{NarInfo, parse_sha256};
use rhizo_core::{StorePath, nar};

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
    let apply = r#"d: d.drvPath + " " + builtins.concatStringsSep "," (d.meta.outputsToInstall or [ (d.outputName or "out") ])"#;
    let out = run("nix", &["eval", "--raw", "--apply", apply, inst])?;
    let (drv, default_outs) = out
        .split_once(' ')
        .ok_or_else(|| BuildError::Host(format!("unexpected output from nix eval: {out:?}")))?;
    let drv_path = StorePath::parse(drv).map_err(|e| BuildError::Host(e.to_string()))?;
    let outputs = outs.unwrap_or_else(|| default_outs.split(',').map(str::to_owned).collect());
    Ok(Target { drv_path, outputs })
}

/// The file the host's Nix sandbox puts at `/bin/sh`, from its
/// `sandbox-paths` setting, as a store path and the path within it.
pub fn sandbox_shell() -> Result<Option<(StorePath, String)>, BuildError> {
    let setting = run("nix", &["config", "show", "sandbox-paths"])?;
    for entry in setting.split_whitespace() {
        if let Some(src) = entry.strip_prefix("/bin/sh=") {
            let rest = src
                .strip_prefix("/nix/store/")
                .ok_or_else(|| BuildError::Host(format!("sandbox shell {src} is not in the store")))?;
            let (base, sub) = rest.split_once('/').unwrap_or((rest, ""));
            let p = StorePath::from_base_name(base).map_err(|e| BuildError::Host(e.to_string()))?;
            return Ok(Some((p, sub.to_owned())));
        }
    }
    Ok(None)
}

/// What the host store records about `path`. URL and compression are left
/// empty: the contents come from the host's `/nix/store`, not a cache.
pub fn path_info(path: &StorePath) -> Result<NarInfo, BuildError> {
    let p = path.to_string();
    let hash = run("nix-store", &["--query", "--hash", &p])?;
    let size = run("nix-store", &["--query", "--size", &p])?;
    let refs = run("nix-store", &["--query", "--references", &p])?;
    let bad = |what: &str| BuildError::Host(format!("{p}: unexpected {what} from nix-store"));
    let mut references: Vec<StorePath> =
        refs.lines().map(StorePath::parse).collect::<Result<_, _>>().map_err(|_| bad("references"))?;
    references.sort();
    Ok(NarInfo {
        store_path: path.clone(),
        url: String::new(),
        compression: "none".into(),
        file_hash: None,
        file_size: None,
        nar_hash: parse_sha256(&hash).ok_or_else(|| bad("hash"))?,
        nar_size: size.parse().map_err(|_| bad("size"))?,
        references,
        deriver: None,
        sigs: Vec::new(),
        ca: None,
    })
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
