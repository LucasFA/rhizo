//! `rhizo sbom`: the software bill of materials of a package, for the tools
//! that look for known vulnerabilities, or for people and agents (`--json`).

use std::process::ExitCode;

use rhizo_build::index::{self, Index};
use rhizo_build::installable::{self, Pinned};
use rhizo_build::sbom::{self, Package};
use rhizo_build::{BuildError, import};
use rhizo_core::flake_lock::LockFile;
use rhizo_core::flake_ref;
use rhizo_core::json::Json;

use crate::query::{warn_missing, with_sources};
use crate::{Opts, USAGE};

fn string(s: impl Into<String>) -> Json {
    Json::String(s.into())
}

fn object<const N: usize>(fields: [(&str, Option<Json>); N]) -> Json {
    Json::Object(fields.into_iter().filter_map(|(k, v)| Some((k.to_owned(), v?))).collect())
}

fn list(items: impl IntoIterator<Item = Json>) -> Json {
    Json::Array(items.into_iter().collect())
}

/// `None` for an empty list or string.
fn some(v: Json) -> Option<Json> {
    match &v {
        Json::Array(a) if a.is_empty() => None,
        Json::String(s) if s.is_empty() => None,
        _ => Some(v),
    }
}

/// The index of the nixpkgs that a flake is, or has as its input `nixpkgs`.
fn nixpkgs(installable: &str, system: &str) -> Option<Index> {
    let load = |flake: &Pinned| Index::load(&index::file(&index::directory().ok()?, flake, system)).ok()?;
    let flake = Pinned::find(installable.split_once('#').map_or(installable, |(flake, _)| flake)).ok()?;
    if flake.url().to_lowercase().contains("nixpkgs") {
        return load(&flake);
    }
    let lock = LockFile::parse(flake.lock()?).ok()?;
    let node = &lock.nodes[lock.resolve(&["nixpkgs".to_owned()]).ok()??];
    load(&Pinned::find(&flake_ref::to_url(node.locked.as_ref()?)?).ok()?)
}

/// As <https://github.com/package-url/purl-spec> says for Nix.
fn purl(p: &Package, index: Option<&Index>) -> Option<Json> {
    let (attr, index) = (p.attr.as_ref()?, index?);
    let mut s = format!("pkg:nix/nixpkgs/{}", flake_ref::encode(attr, ""));
    if !p.version.is_empty() {
        s += &format!("@{}", flake_ref::encode(&p.version, ""));
    }
    let commit = index.rev.as_ref().map(|rev| format!("commit={rev}&")).unwrap_or_default();
    Some(string(format!("{s}?{commit}system={}", index.system)))
}

/// The lines of `--json`.
fn line(p: &Package, all: &[Package], index: Option<&Index>) -> Json {
    let id = |p: &Package| string(p.drv.clone().unwrap_or_else(|| p.paths.first().expect("one").to_string()));
    let or_null = |s: &Option<String>| Some(s.clone().map_or(Json::Null, Json::String));
    let sources = p.sources.iter().map(|d| {
        let hash = d.hash.as_ref().map(|(algo, digest)| string(format!("{algo}:{digest}")));
        object([
            ("url", Some(string(&d.url))),
            ("rev", or_null(&d.rev)),
            ("hash", Some(hash.unwrap_or(Json::Null))),
        ])
    });
    let patches =
        p.patches.iter().map(|p| object([("name", Some(string(&p.name))), ("url", or_null(&p.url))]));
    object([
        ("name", Some(string(&p.name))),
        ("version", Some(string(&p.version))),
        ("drv", or_null(&p.drv)),
        ("paths", Some(list(p.paths.iter().map(|p| string(p.to_string()))))),
        ("root", Some(Json::Bool(p.is_root))),
        ("purl", Some(purl(p, index).unwrap_or(Json::Null))),
        ("sources", Some(list(sources))),
        ("patches", Some(list(patches))),
        ("fixes", Some(list(p.fixes().into_iter().map(string)))),
        ("uses", Some(list(p.uses.iter().map(|i| id(&all[*i]))))),
    ])
}

/// A document of CycloneDX 1.6.
fn cyclonedx(packages: &[Package], index: Option<&Index>) -> Json {
    let id = |p: &Package| p.drv.clone().unwrap_or_else(|| p.paths.first().expect("one").to_string());
    let component = |p: &Package| {
        let sources = p.sources.iter().map(|d| {
            let hash = d.hash.as_ref().and_then(|(algo, digest)| {
                let algo = match algo.as_str() {
                    "md5" => "MD5",
                    "sha1" => "SHA-1",
                    "sha256" => "SHA-256",
                    "sha512" => "SHA-512",
                    _ => return None,
                };
                Some(list([object([("alg", Some(string(algo))), ("content", Some(string(digest)))])]))
            });
            object([
                ("type", Some(string(if d.rev.is_some() { "vcs" } else { "source-distribution" }))),
                ("url", Some(string(&d.url))),
                ("comment", d.rev.as_ref().map(|rev| string(format!("revision {rev}")))),
                ("hashes", hash),
            ])
        });
        let patches = p.patches.iter().map(|patch| {
            let fixes = Package { patches: [patch.clone()].into(), ..Package::default() }.fixes();
            let fixes = fixes.into_iter().map(|cve| {
                object([
                    ("type", Some(string("security"))),
                    ("id", Some(string(&cve))),
                    ("name", Some(string(&cve))),
                ])
            });
            let url = patch.url.clone().unwrap_or_else(|| flake_ref::encode(&patch.name, ""));
            object([
                ("type", Some(string("unofficial"))),
                ("diff", Some(object([("url", Some(string(url)))]))),
                ("resolves", some(list(fixes))),
            ])
        });
        let property =
            |name: &str, value: &str| object([("name", Some(string(name))), ("value", Some(string(value)))]);
        // As sbomnix calls them.
        let paths = p.paths.iter().map(|path| property("nix:output_path", &path.to_string()));
        let drv = p.drv.iter().map(|drv| property("nix:drv_path", drv));
        let kind = match (p.is_root, &p.drv) {
            (true, _) => "application",
            (_, Some(_)) => "library",
            (_, None) => "file",
        };
        let patches = some(list(patches)).map(|patches| object([("patches", Some(patches))]));
        object([
            ("type", Some(string(kind))),
            ("bom-ref", Some(string(id(p)))),
            ("name", Some(string(&p.name))),
            ("version", some(string(&p.version))),
            ("purl", purl(p, index)),
            ("externalReferences", some(list(sources))),
            ("pedigree", patches),
            ("properties", some(list(paths.chain(drv)))),
        ])
    };
    let roots: Vec<&Package> = packages.iter().filter(|p| p.is_root).collect();
    // The document is about one thing, or else all are in the list.
    let about = if let [root] = roots[..] { Some(component(root)) } else { None };
    let others = packages.iter().filter(|p| about.is_none() || !p.is_root).map(component);
    let rhizo = object([
        ("type", Some(string("application"))),
        ("name", Some(string("rhizo"))),
        ("version", Some(string(env!("CARGO_PKG_VERSION")))),
    ]);
    let dependencies = packages.iter().map(|p| {
        let uses = p.uses.iter().map(|i| string(id(&packages[*i])));
        object([("ref", Some(string(id(p)))), ("dependsOn", some(list(uses)))])
    });
    let mut bom = object([
        ("$schema", Some(string("http://cyclonedx.org/schema/bom-1.6.schema.json"))),
        ("bomFormat", Some(string("CycloneDX"))),
        ("specVersion", Some(string("1.6"))),
        ("version", Some(Json::Number("1".into()))),
        ("components", Some(list(others))),
        ("dependencies", Some(list(dependencies))),
        (
            "metadata",
            Some(object([
                ("component", about),
                ("tools", Some(object([("components", Some(list([rhizo])))]))),
            ])),
        ),
    ]);
    // The same package always gives the same document, so it has no time.
    let serial = format!("urn:uuid:{}", sbom::uuid(&bom.dump()));
    if let Json::Object(fields) = &mut bom {
        fields.insert("serialNumber".into(), string(serial));
    }
    bom
}

pub fn sbom(o: &Opts) -> Result<ExitCode, String> {
    if o.args.is_empty() {
        return Err(format!("sbom: expected an installable\n\n{USAGE}"));
    }
    let json = o.has("--json");
    with_sources(o, |sources| {
        let instances = installable::instantiate(&o.args, import::by_default())?;
        let index = nixpkgs(o.args[0], &installable::system());
        let (packages, graph) = sbom::collect(&instances, sources, index.as_ref())?;
        if json {
            packages.iter().for_each(|p| outln!("{}", line(p, &packages, index.as_ref()).dump()));
            let missing = list(graph.missing().iter().map(|p| string(p.to_string())));
            let patches: usize = packages.iter().map(|p| p.patches.len()).sum();
            let number = |n: usize| Some(Json::Number(n.to_string()));
            let summary = object([
                ("packages", number(packages.len())),
                ("patches", number(patches)),
                ("missing", Some(missing)),
            ]);
            outln!("{}", object([("summary", Some(summary))]).dump());
        } else {
            warn_missing(&graph, false);
            if index.is_none() {
                eprintln!(
                    "rhizo: packages have no purl, as there is no index of their nixpkgs (`rhizo index`)"
                );
            }
            outln!("{}", cyclonedx(&packages, index.as_ref()).pretty());
        }
        Ok::<_, BuildError>(ExitCode::SUCCESS)
    })
}
