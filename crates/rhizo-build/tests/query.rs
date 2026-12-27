//! Closure queries compared with what Nix reports for the same paths.
//! Tests skip (and say so) without `nix`; `RHIZO_NETWORK=0` skips the one
//! that asks cache.nixos.org.

use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;

use rhizo_build::query::{self, Source, Sources};
use rhizo_cache::keys::{self, PublicKey};
use rhizo_cache::{BinaryCache, CACHE_NIXOS_ORG};
use rhizo_core::StorePath;
use rhizo_core::graph::Graph;

fn run(args: &[&str]) -> Option<String> {
    let out = Command::new(args[0]).args(&args[1..]).output().ok()?;
    assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
    Some(String::from_utf8(out.stdout).unwrap().trim().to_owned())
}

/// A host store path with a closure of a few paths: the bash running tests.
fn sample() -> Option<StorePath> {
    if run(&["nix", "--version"]).is_none() {
        eprintln!("skipping: nix not found");
        return None;
    }
    let bash = run(&["sh", "-c", "command -v bash"])?;
    let roots = query::roots(&bash).unwrap();
    Some(roots[0].clone())
}

fn paths(lines: &str) -> BTreeSet<StorePath> {
    lines.lines().map(|l| StorePath::parse(l).unwrap()).collect()
}

/// The closure size of `roots` with `without` removed from the graph, by
/// brute force: the definition that `added_sizes` computes quickly.
fn size_without(g: &Graph, roots: &[StorePath], without: &StorePath) -> u64 {
    let mut seen = BTreeSet::new();
    let mut stack: Vec<&StorePath> = roots.iter().filter(|r| *r != without).collect();
    let mut size = 0;
    while let Some(p) = stack.pop() {
        if !seen.insert(p) {
            continue;
        }
        let n = g.get(p).unwrap();
        size += n.nar_size;
        stack.extend(n.references.iter().filter(|r| *r != without));
    }
    size
}

#[test]
fn host_closure_matches_nix() {
    let Some(root) = sample() else { return };
    let roots = [root.clone()];
    let sources = Sources::new(None, true, None);
    let g = sources.graph(&roots).unwrap();
    assert!(g.missing().is_empty());
    assert_eq!(sources.source(&root), Some(Source::Host));

    let s = root.to_string();
    let closure = g.closure(&roots);
    assert_eq!(closure, paths(&run(&["nix-store", "-qR", &s]).unwrap()));
    let size = run(&["nix", "path-info", "-S", &s]).unwrap();
    let size: u64 = size.split_whitespace().nth(1).unwrap().parse().unwrap();
    assert_eq!(g.closure_size(&roots), size);

    let total = g.closure_size(&roots);
    for (p, added) in g.added_sizes(&roots) {
        assert_eq!(added, total - size_without(&g, &roots, &p), "added size of {p}");
        let chain = g.why(&roots, &p).unwrap();
        assert_eq!((chain.first(), chain.last()), (Some(&root), Some(&p)));
        for w in chain.windows(2) {
            assert!(g.get(&w[0]).unwrap().references.contains(&w[1]), "{} does not refer to {}", w[0], w[1]);
        }
        let theirs = paths(&run(&["nix-store", "-q", "--referrers", &p.to_string()]).unwrap());
        let want: Vec<StorePath> = theirs.intersection(&closure).filter(|r| **r != p).cloned().collect();
        assert_eq!(g.referrers(&roots, &p), want, "referrers of {p}");
    }
    assert!(closure.len() > 1, "a closure of one path proves little");
}

#[test]
fn cache_agrees_with_host_store() {
    if std::env::var("RHIZO_NETWORK").as_deref() == Ok("0") {
        eprintln!("skipping: RHIZO_NETWORK=0");
        return;
    }
    let Some(root) = sample() else { return };
    let cache = BinaryCache::new(CACHE_NIXOS_ORG);
    let keys = [PublicKey::parse(keys::CACHE_NIXOS_ORG_KEY).unwrap()];
    let from_cache = Sources::new(None, false, Some((&cache, &keys)));
    let g = match from_cache.graph(std::slice::from_ref(&root)) {
        Ok(g) if g.missing().is_empty() => g,
        Ok(_) => return eprintln!("skipping: {root}'s closure is not all in cache.nixos.org"),
        Err(e) if e.code() == "cache.http" => return eprintln!("skipping: {e}"),
        Err(e) => panic!("{e}"),
    };
    assert_eq!(from_cache.source(&root), Some(Source::Cache));
    let host = Sources::new(None, true, None).graph(std::slice::from_ref(&root)).unwrap();
    for p in g.closure(std::slice::from_ref(&root)) {
        assert_eq!(g.get(&p), host.get(&p), "{p}");
    }
}

#[test]
fn installables_name_store_paths() {
    let Some(root) = sample() else { return };
    let inside = format!("{root}/bin");
    assert_eq!(query::roots(&inside).unwrap(), std::slice::from_ref(&root));
    let e = query::roots("/etc").unwrap_err();
    assert_eq!(e.code(), "build.usage", "{e}");
    assert!(Path::new(&root.to_string()).exists());
}
