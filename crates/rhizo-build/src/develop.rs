//! The environment of a package's build, as a shell (`rhizo develop`).
//!
//! As in Nix, a build that writes down its environment takes the place of the
//! package's own, so what `stdenv` and the hooks of the inputs set up is there.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use rhizo_core::StorePath;
use rhizo_core::store_root::StoreRoot;
use rhizo_eval::{Error, Eval, Value};

use crate::BuildError;
use crate::host::Target;
use crate::installable::{self, Instances};

pub struct Shell {
    /// The first target writes the environment. If there is a second, it has
    /// the Bash for the shell.
    pub instances: Instances,
    /// The Bash of the build. It can't edit lines.
    pub builder: String,
}

/// The environment of a flake's `devShells`, or of a package. For `people`, the
/// shell also gets a Bash that can edit lines.
pub fn shell(installable: &str, build: Option<rhizo_eval::Build>, people: bool) -> Result<Shell, BuildError> {
    let mut builder = String::new();
    let instances = installable::evaluate(&[installable], build, false, |eval, flake, attr, _| {
        let system = installable::system();
        let v = find(eval, flake, attr, &system)?;
        let environment = eval.eval_str(include_str!("develop.nix"), "/")?;
        let environment = eval.call_with(&environment, &Value::str(include_str!("develop.sh")))?;
        let environment = eval.call_with(&environment, &v)?;
        if let Some(b) = eval.select_path(&environment, &["builder"])? {
            builder = eval.to_text(&b)?;
        }
        let target = |v: &Value, outputs| {
            let drv = eval.derivation_path(v)?.ok_or_else(|| Error::new("this is not a package"))?;
            let drv_path = StorePath::parse(&drv).map_err(|e| Error::new(e.to_string()))?;
            Ok::<_, Box<Error>>(Target { drv_path, outputs })
        };
        let mut targets = vec![target(&environment, BTreeSet::new())?];
        // Of the nixpkgs that the flake uses, so that it isn't evaluated twice.
        let places = [&["inputs", "nixpkgs", "legacyPackages"][..], &["legacyPackages"]];
        for place in places.into_iter().filter(|_| people) {
            let place = [place, &[&system, "bashInteractive"]].concat();
            if let Ok(Some(bash)) = eval.select_path(flake, &place) {
                targets.push(target(&bash, BTreeSet::from(["out".to_owned()]))?);
                break;
            }
        }
        Ok(targets)
    })?;
    Ok(Shell { instances, builder })
}

fn find(eval: &Eval, flake: &Value, attr: &[String], system: &str) -> Result<Value, Box<Error>> {
    let shells = ["outputs", "devShells", system];
    let places = match attr {
        [] => vec![[&shells[..], &["default"]].concat(), vec!["outputs", "devShell", system]],
        attr => vec![shells.into_iter().chain(attr.iter().map(String::as_str)).collect()],
    };
    for place in places {
        if let Some(v) = eval.select_path(flake, &place)? {
            return Ok(v);
        }
    }
    installable::in_flake(eval, flake, attr, system)
}

/// What stays from outside, after what the build has.
const KEPT: [&str; 2] = ["PATH", "XDG_DATA_DIRS"];

/// Bash code for the environment, once the store root has what the shell needs.
/// The paths of the package's outputs become directories in `outputs`.
pub fn script(shell: &Shell, store: &StoreRoot, outputs: &Path) -> Result<String, BuildError> {
    let drv_path = &shell.instances.targets[0].drv_path;
    let drv =
        shell.instances.derivation(&drv_path.to_string()).map_err(|e| BuildError::Host(e.to_string()))?;
    let mut environment = String::new();
    let mut rewrites = Vec::new();
    for (name, output) in &drv.outputs {
        let path = StorePath::parse(&output.path).map_err(|e| BuildError::Host(e.to_string()))?;
        environment += &fs::read_to_string(store.real_path(&path))?;
        rewrites.push((output.path.clone(), outputs.join(name).display().to_string()));
    }
    let plain = |c: char| c.is_alphanumeric() || "/._-+@:,".contains(c);
    if rewrites.iter().all(|(_, to)| to.chars().all(plain)) {
        for (from, to) in rewrites {
            environment = environment.replace(&from, &to);
        }
    } else {
        eprintln!("rhizo: $out stays in /nix/store, since {} needs quotes in Bash", outputs.display());
    }
    let mut script = String::from("unset shellHook\n");
    for name in KEPT {
        script += &format!("__rhizo_{name}=${{{name}-}}\n{name}=\n");
    }
    script += &environment;
    for name in KEPT {
        script += &format!(
            "[ -z \"${name}\" ] || {name}+=${{__rhizo_{name}:+:}}\n\
             {name}+=$__rhizo_{name}\nunset __rhizo_{name}\n"
        );
    }
    script += r#"export NIX_BUILD_TOP="$(mktemp -d -t rhizo-develop.XXXXXX)"
export TMP=$NIX_BUILD_TOP TMPDIR=$NIX_BUILD_TOP TEMP=$NIX_BUILD_TOP TEMPDIR=$NIX_BUILD_TOP
if [ -n "${__rhizo_attrs_json-}" ]; then
  export NIX_ATTRS_SH_FILE=$NIX_BUILD_TOP/.attrs.sh NIX_ATTRS_JSON_FILE=$NIX_BUILD_TOP/.attrs.json
  printf '%s\n' "$__rhizo_attrs_sh" >"$NIX_ATTRS_SH_FILE"
  printf '%s\n' "$__rhizo_attrs_json" >"$NIX_ATTRS_JSON_FILE"
  unset __rhizo_attrs_sh __rhizo_attrs_json
fi
eval "${shellHook:-}"
"#;
    Ok(script)
}
