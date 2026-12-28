//! Reading what was built for an evaluation, which is somewhere else than its
//! store path says. That the values are Nix's is tested in `rhizo`.

use std::fs;
use std::os::unix::fs::symlink;
use std::path::PathBuf;
use std::sync::Arc;

use rhizo_core::StorePath;
use rhizo_core::narinfo::NarInfo;
use rhizo_eval::{Build, Options, Realised};

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn info(path: &StorePath, references: &[&StorePath]) -> NarInfo {
    NarInfo {
        store_path: path.clone(),
        url: String::new(),
        compression: "none".into(),
        file_hash: None,
        file_size: None,
        nar_hash: [0; 32],
        nar_size: 0,
        references: references.iter().copied().cloned().collect(),
        deriver: None,
        sigs: Vec::new(),
        ca: None,
    }
}

#[test]
fn links_lead_to_other_store_paths() {
    let dir = TempDir(std::env::temp_dir().join(format!("rhizo-eval-import-{}", std::process::id())));
    let store = dir.0.clone();
    let build: Build = Arc::new(move |evaluated, drv, output| {
        // Out of three paths: `out` has links to `real`, by way of `middle`.
        let out = StorePath::parse(&evaluated.drvs[drv].outputs[output].path).unwrap();
        let other = |c: &str, name| StorePath::from_base_name(&format!("{}-{name}", c.repeat(32))).unwrap();
        let (middle, real) = (other("1", "middle"), other("2", "real"));
        let at = |path: &StorePath| store.join(path.base_name());
        fs::create_dir_all(at(&real).join("lib/deep")).unwrap();
        fs::write(at(&real).join("lib/deep/default.nix"), "[ (toString ./.) (import ../n.nix) ]").unwrap();
        fs::write(at(&real).join("lib/n.nix"), "42").unwrap();
        fs::write(at(&real).join("text"), format!("{middle}, and {out} for which it has no reference"))
            .unwrap();
        symlink(at(&real).file_name().unwrap(), at(&middle)).unwrap();
        fs::create_dir(at(&out)).unwrap();
        symlink(format!("{middle}/lib"), at(&out).join("lib")).unwrap();
        symlink(format!("{real}/text"), at(&out).join("text")).unwrap();
        symlink("loop", at(&out).join("loop")).unwrap();
        let all = [(&out, vec![&middle, &real]), (&middle, vec![&real]), (&real, vec![&middle])];
        let realised =
            |(path, refs): (&StorePath, Vec<_>)| Realised { real: at(path), info: info(path, &refs) };
        Ok(all.into_iter().map(realised).collect())
    });
    let options = Options { pure: true, build: Some(build), ..Options::default() };
    let expr = r#"let
      drv = derivation { name = "x"; system = "s"; builder = "b"; };
    in {
      deep = import "${drv}/lib/deep";
      dir = builtins.readDir "${drv}/lib";
      exists = map (p: builtins.pathExists "${drv}/${p}") [ "lib" "lib/" "lib/n.nix" "lib/n.nix/" "lib/x" "loop" ];
      types = map (p: builtins.readFileType "${drv}/${p}") [ "lib" "lib/n.nix" "text" ];
      n = builtins.readFile "${drv}/lib/n.nix";
      hash = builtins.hashFile "md5" "${drv}/lib/n.nix";
      refers = builtins.getContext (builtins.readFile "/nix/store/22222222222222222222222222222222-real/text");
      link = builtins.getContext (builtins.readFile "${drv}/text");
    }"#;
    let drv = "/nix/store/gwwjwi08fyrbrz2d8zkfvy65nzzq2czp-x";
    let shown = rhizo_eval::run(options, |eval| {
        let shown = eval.eval_str(expr, "/").and_then(|v| eval.to_json_text(&v));
        let looping =
            r#"builtins.readFile "${derivation { name = "x"; system = "s"; builder = "b"; }}/loop""#;
        let looping = eval.eval_str(looping, "/").and_then(|v| eval.to_json_text(&v));
        assert!(looping.err().unwrap().message.contains("too many symbolic links"));
        shown.map_err(|e| eval.explain(&e))
    });
    let want = format!(
        r#"{{"deep":["{drv}/lib/deep",42],"dir":{{"deep":"directory","n.nix":"regular"}},"exists":[true,true,true,false,false,true],"hash":"a1d0c6e83f027327d8461063f4ac58a6","link":{{"/nix/store/11111111111111111111111111111111-middle":{{"path":true}}}},"n":"42","refers":{{"/nix/store/11111111111111111111111111111111-middle":{{"path":true}}}},"types":["symlink","regular","symlink"]}}"#
    );
    assert_eq!(shown.as_deref(), Ok(&*want));
}
