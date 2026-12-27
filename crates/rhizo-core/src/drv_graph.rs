//! The graph of derivations, and what rebuilds when one of them changes
//! (objectives G7). It is about build inputs, where [`crate::graph`] is
//! about the references of finished store paths.

use std::collections::{BTreeMap, BTreeSet};

use crate::derivation::{Derivation, DrvError};

#[derive(Debug, Clone, PartialEq, Eq)]
struct Node {
    /// Input derivations and input sources.
    inputs: Vec<String>,
    outputs: Vec<String>,
    /// The output's path depends on its declared hash alone, not on the inputs.
    fixed: bool,
}

/// Derivations and everything they are built from, by store path.
#[derive(Debug, Clone, Default)]
pub struct DrvGraph {
    nodes: BTreeMap<String, Node>,
    /// Every path after its inputs; sources included.
    order: Vec<String>,
}

/// A derivation that must be built again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rebuild<'a> {
    pub drv: &'a str,
    /// The input that makes it rebuild: of several, the one with the longest
    /// chain of rebuilds behind it.
    pub because: &'a str,
    /// The length of that chain. Derivations with the same depth don't
    /// depend on each other, so the greatest depth is the number of builds
    /// that must run one after another.
    pub depth: usize,
}

impl DrvGraph {
    /// Loads `roots` and all their input derivations with `load`.
    pub fn load(
        roots: impl IntoIterator<Item = String>,
        mut load: impl FnMut(&str) -> Result<Derivation, DrvError>,
    ) -> Result<Self, DrvError> {
        let mut g = Self::default();
        let mut placed = BTreeSet::new();
        // Depth first; `true` marks a path whose inputs are done.
        let mut stack: Vec<(String, bool)> = roots.into_iter().map(|r| (r, false)).collect();
        while let Some((path, done)) = stack.pop() {
            if done || !path.ends_with(".drv") {
                if placed.insert(path.clone()) {
                    g.order.push(path);
                }
                continue;
            }
            if g.nodes.contains_key(&path) {
                continue;
            }
            let drv = load(&path)?;
            let fixed = drv.fixed_output()?.is_some();
            let inputs: Vec<String> = drv.input_drvs.into_keys().chain(drv.input_srcs).collect();
            stack.push((path.clone(), true));
            stack.extend(inputs.iter().filter(|i| !g.nodes.contains_key(*i)).map(|i| (i.clone(), false)));
            let outputs = drv.outputs.into_values().map(|o| o.path).collect();
            g.nodes.insert(path, Node { inputs, outputs, fixed });
        }
        Ok(g)
    }

    /// Every derivation and source, each after its inputs.
    pub fn paths(&self) -> impl Iterator<Item = &str> {
        self.order.iter().map(String::as_str)
    }

    /// The number of derivations, sources not counted.
    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// The output paths of a derivation, and nothing for a source.
    pub fn outputs(&self, path: &str) -> &[String] {
        self.nodes.get(path).map_or(&[], |n| &n.outputs)
    }

    /// Whether `path` is a fixed-output derivation, such as a download.
    pub fn is_fixed(&self, path: &str) -> bool {
        self.nodes.get(path).is_some_and(|n| n.fixed)
    }

    /// The derivations whose outputs change if the outputs of `changed`
    /// (derivations or sources) do, in an order they can be built in.
    /// `changed` itself is not listed, unless one part of it depends on
    /// another.
    ///
    /// A change stops at a fixed-output derivation: a tarball stays the same
    /// tarball when the `curl` that downloads it changes.
    pub fn rebuilds(&self, changed: &BTreeSet<&str>) -> Vec<Rebuild<'_>> {
        let mut depth: BTreeMap<&str, usize> = BTreeMap::new();
        let mut out = Vec::new();
        for path in &self.order {
            let because = self.nodes.get(path).filter(|n| !n.fixed).and_then(|n| {
                let changed = n.inputs.iter().filter_map(|i| Some((*depth.get(i.as_str())?, i.as_str())));
                changed.max_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(a.1)))
            });
            if let Some((d, because)) = because {
                depth.insert(path, d + 1);
                out.push(Rebuild { drv: path, because, depth: d + 1 });
            } else if changed.contains(path.as_str()) {
                depth.insert(path, 0);
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::derivation::Output;

    /// A graph from `(name, fixed, inputs)`; the last entry is the root.
    fn graph(entries: &[(&str, bool, &[&str])]) -> DrvGraph {
        let load = |p: &str| {
            let (_, fixed, inputs) = entries.iter().find(|e| e.0 == p).expect("known");
            let mut d = Derivation::default();
            let hash = if *fixed { "00".to_owned() } else { String::new() };
            d.outputs.insert("out".into(), Output { path: format!("{p}-out"), hash, ..Default::default() });
            for i in *inputs {
                if i.ends_with(".drv") {
                    d.input_drvs.insert(i.to_string(), BTreeSet::new());
                } else {
                    d.input_srcs.insert(i.to_string());
                }
            }
            Ok(d)
        };
        DrvGraph::load([entries.last().unwrap().0.to_owned()], load).unwrap()
    }

    #[test]
    fn changes_spread_but_not_through_fixed_outputs() {
        let g = graph(&[
            ("curl.drv", false, &["patch"]),
            ("tarball.drv", true, &["curl.drv"]),
            ("lib.drv", false, &["tarball.drv"]),
            ("tool.drv", false, &["curl.drv", "lib.drv"]),
            ("app.drv", false, &["lib.drv", "tool.drv", "patch"]),
        ]);
        assert_eq!(g.len(), 5);
        assert_eq!(g.outputs("lib.drv"), ["lib.drv-out"]);
        let names = |changed: &str| -> Vec<(&str, &str, usize)> {
            g.rebuilds(&[changed].into()).iter().map(|r| (r.drv, r.because, r.depth)).collect()
        };
        assert_eq!(names("curl.drv"), [("tool.drv", "curl.drv", 1), ("app.drv", "tool.drv", 2)]);
        assert_eq!(
            names("tarball.drv"),
            [("lib.drv", "tarball.drv", 1), ("tool.drv", "lib.drv", 2), ("app.drv", "tool.drv", 3)]
        );
        assert_eq!(names("patch").len(), 3, "curl, tool, app");
        assert_eq!(names("app.drv"), []);
        assert_eq!(names("unrelated"), []);
    }
}
