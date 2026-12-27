//! The reference graph of store paths, and the closure queries over it
//! (objectives G7): the closure, a chain explaining why a path is in it,
//! the size each path adds, and the difference between two closures.
//!
//! The graph is filled from narinfo-shaped records, whichever store or
//! cache they come from; see [`Graph::load`].

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crate::StorePath;
use crate::narinfo::NarInfo;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    pub nar_size: u64,
    /// References other than the path itself, sorted.
    pub references: Vec<StorePath>,
}

#[derive(Debug, Clone, Default)]
pub struct Graph {
    nodes: BTreeMap<StorePath, Node>,
    /// Paths reached but unknown to every source.
    missing: BTreeSet<StorePath>,
}

impl Graph {
    pub fn insert(&mut self, info: &NarInfo) {
        let mut references: Vec<StorePath> =
            info.references.iter().filter(|r| **r != info.store_path).cloned().collect();
        references.sort();
        self.missing.remove(&info.store_path);
        self.nodes.insert(info.store_path.clone(), Node { nar_size: info.nar_size, references });
    }

    /// Loads the closure of `roots`, asking `fetch` for each breadth-first
    /// layer at once so a source can answer a whole layer in parallel or in
    /// one request. `fetch` returns one entry per path asked, `None` for a
    /// path it doesn't know; such paths are recorded in [`Graph::missing`].
    pub fn load<E>(
        roots: &[StorePath],
        mut fetch: impl FnMut(&[StorePath]) -> Result<Vec<Option<NarInfo>>, E>,
    ) -> Result<Graph, E> {
        let mut g = Graph::default();
        let mut seen: BTreeSet<StorePath> = BTreeSet::new();
        let mut layer: Vec<StorePath> = roots.iter().filter(|r| seen.insert((*r).clone())).cloned().collect();
        while !layer.is_empty() {
            let infos = fetch(&layer)?;
            assert_eq!(infos.len(), layer.len(), "fetch must answer every path asked");
            let mut next = Vec::new();
            for (path, info) in layer.iter().zip(infos) {
                match info {
                    Some(info) => {
                        g.insert(&info);
                        next.extend(info.references.iter().filter(|r| seen.insert((*r).clone())).cloned());
                    }
                    None => {
                        g.missing.insert(path.clone());
                    }
                }
            }
            layer = next;
        }
        Ok(g)
    }

    pub fn get(&self, p: &StorePath) -> Option<&Node> {
        self.nodes.get(p)
    }

    pub fn missing(&self) -> &BTreeSet<StorePath> {
        &self.missing
    }

    fn refs(&self, p: &StorePath) -> &[StorePath] {
        self.nodes.get(p).map_or(&[], |n| &n.references)
    }

    fn size(&self, p: &StorePath) -> u64 {
        self.nodes.get(p).map_or(0, |n| n.nar_size)
    }

    /// Every path reachable from `roots`, the roots included.
    pub fn closure(&self, roots: &[StorePath]) -> BTreeSet<StorePath> {
        let mut seen: BTreeSet<StorePath> = roots.iter().cloned().collect();
        let mut stack: Vec<&StorePath> = roots.iter().collect();
        while let Some(p) = stack.pop() {
            for r in self.refs(p) {
                if seen.insert(r.clone()) {
                    stack.push(r);
                }
            }
        }
        seen
    }

    pub fn closure_size(&self, roots: &[StorePath]) -> u64 {
        self.closure(roots).iter().map(|p| self.size(p)).sum()
    }

    /// The closure of `roots` with every path after the paths it refers to.
    pub fn topo_order(&self, roots: &[StorePath]) -> Vec<StorePath> {
        let mut order = Vec::new();
        let mut seen = BTreeSet::new();
        // Iterative post-order DFS; `true` marks a path whose references are done.
        let mut stack: Vec<(&StorePath, bool)> = roots.iter().rev().map(|r| (r, false)).collect();
        while let Some((p, done)) = stack.pop() {
            if done {
                order.push(p.clone());
            } else if seen.insert(p) {
                stack.push((p, true));
                stack.extend(self.refs(p).iter().rev().filter(|r| !seen.contains(r)).map(|r| (r, false)));
            }
        }
        order
    }

    /// A shortest reference chain from one of `roots` to `target`, both
    /// ends included, or `None` if `target` is not in their closure. Ties go
    /// to the first root and the first reference in sorted order.
    pub fn why(&self, roots: &[StorePath], target: &StorePath) -> Option<Vec<StorePath>> {
        let mut parent: BTreeMap<&StorePath, Option<&StorePath>> = BTreeMap::new();
        let mut queue = VecDeque::new();
        for r in roots {
            if !parent.contains_key(r) {
                parent.insert(r, None);
                queue.push_back(r);
            }
        }
        while let Some(p) = queue.pop_front() {
            if p == target {
                let mut chain = vec![p.clone()];
                let mut cur = p;
                while let Some(Some(up)) = parent.get(cur) {
                    chain.push((*up).clone());
                    cur = up;
                }
                chain.reverse();
                return Some(chain);
            }
            for r in self.refs(p) {
                if !parent.contains_key(r) {
                    parent.insert(r, Some(p));
                    queue.push_back(r);
                }
            }
        }
        None
    }

    /// The paths in the closure of `roots` that refer to `target` directly.
    pub fn referrers(&self, roots: &[StorePath], target: &StorePath) -> Vec<StorePath> {
        self.closure(roots).into_iter().filter(|p| p != target && self.refs(p).contains(target)).collect()
    }

    /// For each path in the closure of `roots`, the size it adds: the total
    /// size of the paths that would leave the closure if it did (the path
    /// and everything only reachable through it). These are the subtrees of
    /// the dominator tree, computed with Cooper, Harvey and Kennedy's
    /// iterative algorithm over a virtual root that refers to every root.
    pub fn added_sizes(&self, roots: &[StorePath]) -> BTreeMap<StorePath, u64> {
        // Number the closure in reverse post-order from the virtual root (0).
        let mut index: BTreeMap<&StorePath, usize> = BTreeMap::new();
        let mut post: Vec<&StorePath> = Vec::new();
        let mut seen: BTreeSet<&StorePath> = BTreeSet::new();
        let mut stack: Vec<(&StorePath, bool)> = roots.iter().rev().map(|r| (r, false)).collect();
        while let Some((p, done)) = stack.pop() {
            if done {
                post.push(p);
            } else if seen.insert(p) {
                stack.push((p, true));
                stack.extend(self.refs(p).iter().rev().filter(|r| !seen.contains(r)).map(|r| (r, false)));
            }
        }
        let n = post.len() + 1;
        let mut nodes: Vec<&StorePath> = Vec::with_capacity(n);
        for (i, p) in post.iter().rev().enumerate() {
            index.insert(p, i + 1);
            nodes.push(p);
        }
        let mut preds: Vec<Vec<usize>> = vec![Vec::new(); n];
        for r in roots {
            preds[index[r]].push(0);
        }
        for (i, p) in nodes.iter().enumerate() {
            for r in self.refs(p) {
                preds[index[r]].push(i + 1);
            }
        }

        const UNDEF: usize = usize::MAX;
        let mut idom = vec![UNDEF; n];
        idom[0] = 0;
        let intersect = |idom: &[usize], mut a: usize, mut b: usize| {
            while a != b {
                while a > b {
                    a = idom[a];
                }
                while b > a {
                    b = idom[b];
                }
            }
            a
        };
        let mut changed = true;
        while changed {
            changed = false;
            for v in 1..n {
                let mut new = UNDEF;
                for &u in &preds[v] {
                    if idom[u] != UNDEF {
                        new = if new == UNDEF { u } else { intersect(&idom, u, new) };
                    }
                }
                if new != idom[v] {
                    idom[v] = new;
                    changed = true;
                }
            }
        }

        // A node's dominator comes before it in reverse post-order, so
        // summing from the back accumulates each subtree into its root.
        let mut added: Vec<u64> = std::iter::once(0).chain(nodes.iter().map(|p| self.size(p))).collect();
        for v in (1..n).rev() {
            added[idom[v]] += added[v];
        }
        nodes.iter().enumerate().map(|(i, p)| ((*p).clone(), added[i + 1])).collect()
    }
}

/// Splits a store path name into a package name and a version the way
/// Nix's `builtins.parseDrvName` does: at the first `-` that is not
/// followed by a letter.
pub fn parse_name(name: &str) -> (&str, &str) {
    let b = name.as_bytes();
    for i in 0..b.len() {
        if b[i] == b'-' && b.get(i + 1).is_some_and(|c| !c.is_ascii_alphabetic()) {
            return (&name[..i], &name[i + 1..]);
        }
    }
    (name, "")
}

/// How one package name differs between two closures.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NameDiff {
    pub name: String,
    pub before: BTreeSet<String>,
    pub after: BTreeSet<String>,
    pub size_before: u64,
    pub size_after: u64,
    /// The versions are equal but the store paths are not.
    pub rebuilt: bool,
}

impl NameDiff {
    pub fn kind(&self) -> &'static str {
        match (self.before.is_empty(), self.after.is_empty()) {
            (true, _) => "added",
            (_, true) => "removed",
            _ if self.before != self.after => "changed",
            _ => "rebuilt",
        }
    }
}

/// Compares two closures (paths with their sizes) by package name, as
/// tools like nvd do. Names whose paths are identical are left out.
pub fn diff(before: &BTreeMap<StorePath, u64>, after: &BTreeMap<StorePath, u64>) -> Vec<NameDiff> {
    #[derive(Default)]
    struct Side {
        versions: BTreeSet<String>,
        paths: BTreeSet<StorePath>,
        size: u64,
    }
    let mut by_name: BTreeMap<String, (Side, Side)> = BTreeMap::new();
    for (closure, after_side) in [(before, false), (after, true)] {
        for (p, size) in closure {
            let (name, version) = parse_name(p.name());
            let entry = by_name.entry(name.to_owned()).or_default();
            let side = if after_side { &mut entry.1 } else { &mut entry.0 };
            side.versions.insert(version.to_owned());
            side.paths.insert(p.clone());
            side.size += size;
        }
    }
    by_name
        .into_iter()
        .filter(|(_, (b, a))| b.paths != a.paths)
        .map(|(name, (b, a))| NameDiff {
            rebuilt: b.versions == a.versions,
            name,
            before: b.versions,
            after: a.versions,
            size_before: b.size,
            size_after: a.size,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sp(name: &str) -> StorePath {
        let h = crate::nixbase32::encode(&crate::hash::sha256(name.as_bytes())[..20]);
        StorePath::from_base_name(&format!("{h}-{name}")).unwrap()
    }

    /// A graph from `(name, size, references)` entries.
    fn graph(entries: &[(&str, u64, &[&str])]) -> Graph {
        let paths: BTreeMap<&str, StorePath> = entries.iter().map(|(n, _, _)| (*n, sp(n))).collect();
        let mut g = Graph::default();
        for (n, size, refs) in entries {
            g.insert(&NarInfo {
                store_path: paths[n].clone(),
                url: String::new(),
                compression: "none".into(),
                file_hash: None,
                file_size: None,
                nar_hash: [0; 32],
                nar_size: *size,
                references: refs.iter().map(|r| paths[r].clone()).collect(),
                deriver: None,
                sigs: Vec::new(),
                ca: None,
            });
        }
        g
    }

    #[test]
    fn closure_why_and_added_sizes() {
        // app -> lib -> libc; app -> tool -> libc; tool -> helper (only via tool).
        let g = graph(&[
            ("app", 1, &["lib", "tool", "app"]),
            ("lib", 10, &["libc"]),
            ("tool", 100, &["libc", "helperx"]),
            ("helperx", 1000, &[]),
            ("libc", 10000, &[]),
        ]);
        let app = [sp("app")];
        assert_eq!(g.closure(&app).len(), 5);
        assert_eq!(g.closure_size(&app), 11111);
        assert_eq!(g.why(&app, &sp("libc")).unwrap(), vec![sp("app"), sp("lib"), sp("libc")]);
        assert_eq!(g.why(&[sp("lib")], &sp("helperx")), None);
        assert_eq!(g.referrers(&app, &sp("libc")), vec![sp("lib"), sp("tool")]);
        let added = g.added_sizes(&app);
        assert_eq!(added[&sp("app")], 11111);
        assert_eq!(added[&sp("tool")], 1100, "tool keeps helperx alive, but not libc");
        assert_eq!(added[&sp("lib")], 10);
        assert_eq!(added[&sp("libc")], 10000);
        let order = g.topo_order(&app);
        let pos = |n: &str| order.iter().position(|p| *p == sp(n)).unwrap();
        assert!(pos("libc") < pos("lib") && pos("helperx") < pos("tool") && pos("tool") < pos("app"));
        assert_eq!(order.len(), 5);
    }

    #[test]
    fn added_sizes_with_several_roots_and_cycles() {
        let g = graph(&[
            ("a", 1, &["shared", "bb"]),
            ("bb", 2, &["a"]),
            ("shared", 4, &[]),
            ("cccc", 8, &["shared"]),
        ]);
        let added = g.added_sizes(&[sp("a"), sp("cccc")]);
        assert_eq!(added[&sp("a")], 3, "a and bb keep each other, shared is also kept by cccc");
        assert_eq!(added[&sp("shared")], 4);
        assert_eq!(added[&sp("cccc")], 8);
    }

    #[test]
    fn load_records_missing_paths() {
        let full = graph(&[("top", 1, &["mid"]), ("mid", 2, &["gone"]), ("gone", 3, &[])]);
        let mut asked = Vec::new();
        let g = Graph::load(&[sp("top")], |layer: &[StorePath]| {
            asked.push(layer.len());
            Ok::<_, ()>(
                layer
                    .iter()
                    .map(|p| {
                        (p != &sp("gone")).then(|| NarInfo {
                            store_path: p.clone(),
                            url: String::new(),
                            compression: "none".into(),
                            file_hash: None,
                            file_size: None,
                            nar_hash: [0; 32],
                            nar_size: full.get(p).unwrap().nar_size,
                            references: full.get(p).unwrap().references.clone(),
                            deriver: None,
                            sigs: Vec::new(),
                            ca: None,
                        })
                    })
                    .collect(),
            )
        })
        .unwrap();
        assert_eq!(asked, [1, 1, 1]);
        assert_eq!(g.missing().iter().collect::<Vec<_>>(), [&sp("gone")]);
        assert_eq!(g.closure_size(&[sp("top")]), 3);
    }

    #[test]
    fn names_split_like_parse_drv_name() {
        assert_eq!(parse_name("hello-2.12.3"), ("hello", "2.12.3"));
        assert_eq!(parse_name("gcc-wrapper-14.3.0"), ("gcc-wrapper", "14.3.0"));
        assert_eq!(parse_name("glibc-2.44-79-bin"), ("glibc", "2.44-79-bin"));
        assert_eq!(parse_name("source"), ("source", ""));
        assert_eq!(parse_name("foo-"), ("foo-", ""));
        assert_eq!(parse_name("x-_y"), ("x", "_y"));
    }

    #[test]
    fn diff_by_name() {
        let m = |xs: &[(&str, u64)]| xs.iter().map(|(n, s)| (sp(n), *s)).collect::<BTreeMap<_, _>>();
        let before = m(&[("hello-1.0", 5), ("same-1", 1), ("gone-2", 7)]);
        let after = m(&[("hello-1.10", 6), ("same-1", 1), ("newpkg-3", 9)]);
        let d = diff(&before, &after);
        let kinds: Vec<(&str, &str)> = d.iter().map(|x| (x.name.as_str(), x.kind())).collect();
        assert_eq!(kinds, [("gone", "removed"), ("hello", "changed"), ("newpkg", "added")]);
        assert_eq!((d[1].size_before, d[1].size_after), (5, 6));
    }
}
