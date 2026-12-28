//! What the closure of a package consists of: which programs and libraries,
//! from which sources, with which patches. Derivations say all that.

use std::collections::{BTreeMap, BTreeSet};

use rhizo_core::derivation::Derivation;
use rhizo_core::drv_graph::DrvGraph;
use rhizo_core::graph::{Graph, parse_name};
use rhizo_core::json::{self, Json};
use rhizo_core::store_path::IngestionMethod;
use rhizo_core::{DrvError, StorePath, hash};

use crate::BuildError;
use crate::index::{Entry, Index};
use crate::installable::Instances;
use crate::query::{Sources, outputs_of};

/// Something that was downloaded.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Download {
    pub url: String,
    /// The commit, if it is a repository.
    pub rev: Option<String>,
    /// The algorithm and hexadecimal digest of the file. Nothing for what was
    /// unpacked: that hash is about the files in it.
    pub hash: Option<(String, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Patch {
    pub name: String,
    pub url: Option<String>,
}

/// All that comes from one derivation, or a file that comes from none.
#[derive(Debug, Default)]
pub struct Package {
    pub name: String,
    pub version: String,
    pub drv: Option<String>,
    /// Its outputs in the closure.
    pub paths: BTreeSet<StorePath>,
    pub is_root: bool,
    /// Its attribute in nixpkgs, if an index was there to ask.
    pub attr: Option<String>,
    pub sources: BTreeSet<Download>,
    pub patches: BTreeSet<Patch>,
    /// The packages that it refers to, by position.
    pub uses: BTreeSet<usize>,
}

impl Package {
    /// The CVEs that patches are named after.
    pub fn fixes(&self) -> BTreeSet<String> {
        let names = self.patches.iter().flat_map(|p| [Some(p.name.as_str()), p.url.as_deref()]);
        names.flatten().flat_map(cves).collect()
    }
}

/// `CVE-2024-12345`, in any case.
fn cves(text: &str) -> Vec<String> {
    let text = text.to_ascii_uppercase();
    let digits = |s: &str| s.bytes().take_while(u8::is_ascii_digit).count();
    let number = |rest: &str| {
        let (year, rest) = rest.split_at_checked(4)?;
        let number = rest.strip_prefix(['-', '_'])?;
        let n = digits(number);
        (digits(year) == 4 && n >= 4).then(|| format!("CVE-{year}-{}", &number[..n]))
    };
    text.match_indices("CVE").filter_map(|(i, _)| number(text[i + 3..].strip_prefix(['-', '_'])?)).collect()
}

/// A derivation's attributes, structured or not.
struct Env<'d> {
    drv: &'d Derivation,
    structured: Option<Json>,
}

impl<'d> Env<'d> {
    fn new(drv: &'d Derivation) -> Env<'d> {
        Env { drv, structured: drv.env.get("__json").and_then(|text| json::parse(text).ok()) }
    }

    /// The words of an attribute.
    fn words(&self, name: &str) -> Vec<String> {
        fn add(v: &Json, out: &mut Vec<String>) {
            match v {
                Json::String(s) => out.extend(s.split_whitespace().map(str::to_owned)),
                Json::Array(all) => all.iter().for_each(|v| add(v, out)),
                _ => {}
            }
        }
        let mut out = Vec::new();
        match &self.structured {
            Some(all) => all.get(name).into_iter().for_each(|v| add(v, &mut out)),
            None => out.extend(
                self.drv.env.get(name).into_iter().flat_map(|s| s.split_whitespace()).map(str::to_owned),
            ),
        }
        out
    }

    fn word(&self, name: &str) -> Option<String> {
        self.words(name).into_iter().next()
    }
}

/// The store path that a word is, or is in.
fn store_path(word: &str) -> Option<String> {
    let base = word.strip_prefix("/nix/store/")?.split('/').next()?;
    StorePath::from_base_name(base).ok().map(|p| p.to_string())
}

struct Collector<'a> {
    instances: &'a Instances,
    /// Which derivation makes a path.
    makers: BTreeMap<String, String>,
}

impl Collector<'_> {
    fn download(&self, drv: &Derivation) -> Result<Option<Download>, DrvError> {
        let Some(fixed) = drv.fixed_output()? else { return Ok(None) };
        let env = Env::new(drv);
        let Some(url) = env.word("url").or_else(|| env.word("urls")) else { return Ok(None) };
        let rev = env.word("rev").or_else(|| env.word("tag"));
        let hash = (fixed.method == IngestionMethod::Flat)
            .then(|| (fixed.algo.to_owned(), fixed.hash_hex.to_owned()));
        Ok(Some(Download { url, rev, hash }))
    }

    /// Adds the sources and patches that `drv` starts from. A source can be a
    /// derivation that has patched another one.
    fn sources(&self, drv: &Derivation, package: &mut Package, depth: usize) -> Result<(), DrvError> {
        let env = Env::new(drv);
        for path in ["src", "srcs"].iter().flat_map(|name| env.words(name)).filter_map(|w| store_path(&w)) {
            let Some(maker) = self.makers.get(&path) else { continue };
            let source = self.instances.derivation(maker)?;
            match self.download(&source)? {
                Some(download) => drop(package.sources.insert(download)),
                None if depth < 5 => self.sources(&source, package, depth + 1)?,
                None => {}
            }
        }
        for word in env.words("patches") {
            let Some(path) = store_path(&word) else { continue };
            let name = word.rsplit('/').next().unwrap_or(&word);
            let name = if word == path { name.split_once('-').map_or(name, |(_, name)| name) } else { name };
            let maker = self.makers.get(&path).map(|drv| self.instances.derivation(drv)).transpose()?;
            let url = maker.map(|drv| self.download(&drv)).transpose()?.flatten().map(|d| d.url);
            package.patches.insert(Patch { name: name.to_owned(), url });
        }
        Ok(())
    }
}

/// The packages in the closure of what `instances` are, and the paths that no
/// source knows, whose references are missing.
pub fn collect(
    instances: &Instances,
    sources: &Sources,
    index: Option<&Index>,
) -> Result<(Vec<Package>, Graph), BuildError> {
    let mut roots = Vec::new();
    for target in &instances.targets {
        roots.extend(outputs_of(instances, target)?);
    }
    let graph = sources.graph(&roots)?;
    let drvs = instances.targets.iter().map(|t| t.drv_path.to_string());
    let drvs = DrvGraph::load(drvs, |path| instances.derivation(path))?;
    let made = drvs.paths().flat_map(|drv| drvs.outputs(drv).iter().map(|out| (out.clone(), drv.to_owned())));
    let collector = Collector { instances, makers: made.collect() };

    let mut paths = graph.closure(&roots);
    paths.extend(graph.missing().iter().cloned());
    paths.extend(roots.iter().cloned());
    let mut packages: Vec<Package> = Vec::new();
    let mut places: BTreeMap<String, usize> = BTreeMap::new();
    let mut place_of: BTreeMap<&StorePath, usize> = BTreeMap::new();
    for path in &paths {
        let maker = collector.makers.get(&path.to_string());
        let key = maker.cloned().unwrap_or_else(|| path.to_string());
        let place = match places.get(&key) {
            Some(place) => *place,
            None => {
                let mut package = Package { drv: maker.cloned(), ..Package::default() };
                match maker {
                    Some(maker) => {
                        let drv = instances.derivation(maker)?;
                        let env = Env::new(&drv);
                        let full = env.word("name").unwrap_or_else(|| path.name().to_owned());
                        let (name, version) = parse_name(&full);
                        package.name = env.word("pname").unwrap_or_else(|| name.to_owned());
                        package.version = env.word("version").unwrap_or_else(|| version.to_owned());
                        match collector.download(&drv)? {
                            Some(download) => drop(package.sources.insert(download)),
                            None => collector.sources(&drv, &mut package, 0)?,
                        }
                    }
                    None => package.name = path.name().to_owned(),
                }
                packages.push(package);
                places.insert(key, packages.len() - 1);
                packages.len() - 1
            }
        };
        packages[place].paths.insert(path.clone());
        packages[place].is_root |= roots.contains(path);
        place_of.insert(path, place);
    }
    for path in &paths {
        let place = place_of[path];
        let uses = graph.get(path).into_iter().flat_map(|node| &node.references);
        let uses: Vec<usize> =
            uses.filter_map(|p| place_of.get(p).copied()).filter(|p| *p != place).collect();
        packages[place].uses.extend(uses);
    }
    if let Some(index) = index {
        for (attr, entry) in index.entries() {
            let Entry::Package { outputs, .. } = entry else { continue };
            for place in outputs.values().filter_map(|path| place_of.get(path)) {
                // Of several names, the shortest is what people use.
                let known = &mut packages[*place].attr;
                if known.as_ref().is_none_or(|known| attr.len() < known.len()) {
                    *known = Some(attr.to_owned());
                }
            }
        }
    }
    Ok((packages, graph))
}

/// A UUID that depends on `text` alone (version 8 of RFC 9562).
pub fn uuid(text: &str) -> String {
    let mut bytes = hash::sha256(text)[..16].to_vec();
    bytes[6] = bytes[6] & 0x0f | 0x80;
    bytes[8] = bytes[8] & 0x3f | 0x80;
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    [&hex[..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..]].join("-")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cves_in_names() {
        for (name, found) in [
            ("CVE-2024-12345.patch", vec!["CVE-2024-12345"]),
            ("fix-cve-2019-1234-and-CVE_2020_56789", vec!["CVE-2019-1234", "CVE-2020-56789"]),
            ("CVE-2024-123.patch CVE CVE- CVE-é024-1234", vec![]),
        ] {
            assert_eq!(cves(name), found, "{name}");
        }
    }
}
