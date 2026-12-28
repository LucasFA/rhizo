//! Flake references: URLs such as `github:NixOS/nixpkgs/nixos-unstable` and
//! the attributes that mean the same, as in lock files.

use std::collections::BTreeMap;

use crate::json::Json;

/// The attributes of a flake reference.
pub type Attrs = BTreeMap<String, Json>;

/// Percent-encodes all but letters, digits, `-._~` and `extra`.
pub fn encode(s: &str, extra: &str) -> String {
    let mut out = String::new();
    for &b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) || extra.as_bytes().contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Without `%20` and the like.
pub fn decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = b.get(i + 1..i + 3).and_then(|h| u8::from_str_radix(std::str::from_utf8(h).ok()?, 16).ok());
        match (b[i], hex) {
            (b'%', Some(v)) => {
                out.push(v);
                i += 3;
            }
            (c, _) => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn attr_text(v: &Json) -> Option<String> {
    match v {
        Json::String(s) => Some(s.clone()),
        Json::Number(n) => Some(n.clone()),
        Json::Bool(b) => Some(if *b { "1".into() } else { "0".into() }),
        _ => None,
    }
}

/// The URL Nix prints for a flake reference given as attributes (as
/// `builtins.flakeRefToString` does), or `None` for input types rhizo
/// doesn't render.
pub fn to_url(attrs: &Attrs) -> Option<String> {
    let s = |k: &str| attrs.get(k).and_then(Json::as_str);
    let truthy = |k: &str| matches!(attrs.get(k), Some(Json::Bool(true)));
    let mut query: BTreeMap<String, String> = BTreeMap::new();
    let keep = |query: &mut BTreeMap<String, String>, k: &str| {
        if let Some(v) = attrs.get(k).and_then(attr_text) {
            query.insert(k.to_owned(), v);
        }
    };
    // Splits a URL into the part before the query and its decoded query.
    let split = |url: &str, query: &mut BTreeMap<String, String>| -> String {
        let (base, q) = url.split_once('?').unwrap_or((url, ""));
        query.extend(parse_query(q));
        base.to_owned()
    };
    let base = match s("type")? {
        t @ ("github" | "gitlab" | "sourcehut") => {
            let mut p = format!("{t}:{}/{}", encode(s("owner")?, ":@"), encode(s("repo")?, ":@"));
            if let Some(r) = s("rev").or(s("ref")) {
                p.push('/');
                p.push_str(&encode(r, ":@/"));
            }
            for k in ["dir", "host", "narHash"] {
                keep(&mut query, k);
            }
            p
        }
        "git" => {
            let url = split(s("url")?, &mut query);
            for k in ["ref", "rev", "dir"] {
                keep(&mut query, k);
            }
            for k in ["shallow", "submodules", "lfs", "exportIgnore"] {
                if truthy(k) {
                    query.insert(k.to_owned(), "1".into());
                }
            }
            if url.starts_with("git:") { url } else { format!("git+{url}") }
        }
        "path" => {
            for k in attrs.keys().filter(|k| !["type", "path"].contains(&k.as_str())) {
                keep(&mut query, k);
            }
            format!("path:{}", encode(s("path")?, ":@/"))
        }
        "tarball" | "file" => {
            let url = split(s("url")?, &mut query);
            for k in ["dir", "narHash"] {
                keep(&mut query, k);
            }
            url
        }
        "indirect" => {
            let mut p = format!("flake:{}", s("id")?);
            for r in [s("ref"), s("rev")].into_iter().flatten() {
                p.push('/');
                p.push_str(&encode(r, ":@/"));
            }
            keep(&mut query, "dir");
            p
        }
        _ => return None,
    };
    Some(base + &show_query(&query))
}

/// The same reference without a `dir` in its address: old lock files have it
/// both there and as an attribute.
pub fn canonical(attrs: &Attrs) -> Attrs {
    let mut attrs = attrs.clone();
    let dir = attrs.get("dir").and_then(Json::as_str).filter(|dir| !dir.is_empty());
    if let (Some(dir), Some((url, query))) =
        (dir, attrs.get("url").and_then(Json::as_str).and_then(|url| url.split_once('?')))
    {
        let mut query = parse_query(query);
        if query.get("dir").is_some_and(|d| d == dir) {
            query.remove("dir");
            let url = format!("{url}{}", show_query(&query));
            attrs.insert("url".into(), Json::String(url));
        }
    }
    attrs
}

type Query = BTreeMap<String, String>;

fn parse_query(query: &str) -> Query {
    let pair = |kv: &str| {
        let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
        (decode(k), decode(v))
    };
    query.split('&').filter(|kv| !kv.is_empty()).map(pair).collect()
}

fn show_query(query: &Query) -> String {
    let pairs: Vec<_> =
        query.iter().map(|(k, v)| format!("{}={}", encode(k, ":@/?"), encode(v, ":@/?"))).collect();
    if pairs.is_empty() { String::new() } else { format!("?{}", pairs.join("&")) }
}

fn is_rev(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// A name of the registry, as in `nixpkgs/nixos-unstable`.
fn is_id(s: &str) -> bool {
    s.starts_with(|c: char| c.is_ascii_alphabetic())
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
}

fn is_ref(s: &str) -> bool {
    s.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '@')
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"_./@+-".contains(&b))
}

/// Whether it is a relative path, without `path:`.
pub fn is_relative(url: &str) -> bool {
    let is_path = |attrs: &Attrs| attrs["type"].as_str() == Some("path");
    !url.starts_with(['/']) && !url.starts_with("path:") && parse(url, true).is_ok_and(|a| is_path(&a))
}

/// Splits `ref/rev`, `ref` or `rev`, where the `ref` has no slash.
fn one_name(s: &str) -> Option<(Option<&str>, Option<&str>)> {
    match s.rsplit_once('/') {
        _ if is_rev(s) => Some((None, Some(s))),
        Some((name, rev)) if is_ref(name) && !name.contains('/') && is_rev(rev) => {
            Some((Some(name), Some(rev)))
        }
        None if is_ref(s) => Some((Some(s), None)),
        _ => None,
    }
}

fn set(attrs: &mut Attrs, key: &str, value: &str) -> Option<Json> {
    attrs.insert(key.to_owned(), Json::String(value.to_owned()))
}

/// The attributes that a URL (without fragment) means, as from
/// `builtins.parseFlakeRef`. What has no scheme and isn't a name of the
/// registry is a path, which may be relative (the builtin refuses that). An
/// input that isn't a flake may be a single file.
pub fn parse(url: &str, is_flake: bool) -> Result<Attrs, String> {
    let bad = |why: &str| Err(format!("{url:?} is not a flake reference: {why}"));
    let mut attrs = Attrs::new();
    let (id, rest) = url.split_once('/').map_or((url, None), |(id, rest)| (id, Some(rest)));
    if is_id(id)
        && let Some((name, rev)) = rest.map_or(Some((None, None)), one_name)
    {
        set(&mut attrs, "type", "indirect");
        set(&mut attrs, "id", id);
        name.map(|name| set(&mut attrs, "ref", name));
        rev.map(|rev| set(&mut attrs, "rev", rev));
        return Ok(attrs);
    }
    let (base, query) = url.split_once('?').unwrap_or((url, ""));
    let mut query = parse_query(query);
    if let Some(dir) = query.remove("dir").filter(|dir| !dir.is_empty()) {
        set(&mut attrs, "dir", &dir);
    }
    let (scheme, rest) = match base.split_once(':') {
        Some((scheme, rest)) if !scheme.contains('/') => (scheme, rest),
        _ => ("path", base),
    };
    let (kind, transport) = scheme.split_once('+').map_or((None, scheme), |(kind, t)| (Some(kind), t));
    let is_archive = || {
        let endings = [".zip", ".tar", ".tgz", ".tar.gz", ".tar.xz", ".tar.bz2", ".tar.zst"];
        endings.iter().any(|end| base.ends_with(end))
    };
    match scheme {
        "github" | "gitlab" | "sourcehut" => {
            let mut parts = rest.split('/').filter(|part| !part.is_empty()).map(decode);
            let (Some(owner), Some(repo)) = (parts.next(), parts.next()) else {
                return bad("it needs an owner and a repository");
            };
            set(&mut attrs, "type", scheme);
            set(&mut attrs, "owner", &owner);
            set(&mut attrs, "repo", &repo);
            let at = parts.collect::<Vec<_>>().join("/");
            if !at.is_empty() {
                set(&mut attrs, if is_rev(&at) { "rev" } else { "ref" }, &at);
            }
            for (key, value) in query {
                let is_new = matches!(&*key, "ref" | "rev" | "host" | "narHash");
                if !is_new || set(&mut attrs, &key, &value).is_some() {
                    return bad(&format!("'{key}' has no meaning there"));
                }
            }
            if attrs.contains_key("ref") && attrs.contains_key("rev") {
                return bad("it has both a commit and a branch or tag");
            }
        }
        "flake" => {
            let (id, rest) = rest.split_once('/').map_or((rest, None), |(id, rest)| (id, Some(rest)));
            let Some((name, rev)) = rest.map_or(Some((None, None)), one_name) else {
                return bad("not a branch, tag or commit");
            };
            if !is_id(id) {
                return bad("not a name of the registry");
            }
            set(&mut attrs, "type", "indirect");
            set(&mut attrs, "id", id);
            name.map(|name| set(&mut attrs, "ref", name));
            rev.map(|rev| set(&mut attrs, "rev", rev));
        }
        "path" => {
            set(&mut attrs, "type", "path");
            // `path:///x` is `/x`.
            set(
                &mut attrs,
                "path",
                &decode(rest.strip_prefix("//").filter(|p| p.starts_with('/')).unwrap_or(rest)),
            );
            for (key, value) in query {
                match &*key {
                    "rev" | "narHash" => drop(set(&mut attrs, &key, &value)),
                    "revCount" | "lastModified" if value.parse::<u64>().is_ok() => {
                        attrs.insert(key, Json::Number(value));
                    }
                    _ => return bad(&format!("'{key}' has no meaning there")),
                }
            }
        }
        _ if kind == Some("git") || scheme == "git" => {
            set(&mut attrs, "type", "git");
            let mut others = Query::new();
            for (key, value) in query {
                match &*key {
                    "ref" | "rev" => drop(set(&mut attrs, &key, &value)),
                    "shallow" | "submodules" | "lfs" | "exportIgnore" | "allRefs" | "verifyCommit" => {
                        attrs.insert(key, Json::Bool(value == "1"));
                    }
                    _ => drop(others.insert(key, value)),
                }
            }
            let url = format!("{transport}:{rest}{}", show_query(&others));
            attrs.insert("url".into(), Json::String(url));
        }
        _ if matches!(transport, "http" | "https" | "file")
            && matches!(kind, None | Some("tarball" | "file")) =>
        {
            let is_tree = kind.map_or_else(|| is_flake || is_archive(), |kind| kind == "tarball");
            set(&mut attrs, "type", if is_tree { "tarball" } else { "file" });
            for key in ["narHash", "rev"] {
                query.remove(key).map(|value| set(&mut attrs, key, &value));
            }
            for key in ["revCount", "lastModified"] {
                if let Some(value) = query.remove(key).filter(|value| value.parse::<u64>().is_ok()) {
                    attrs.insert(key.into(), Json::Number(value));
                }
            }
            for key in ["type", "url", "name", "unpack"] {
                query.remove(key);
            }
            let url = format!("{transport}:{rest}{}", show_query(&query));
            attrs.insert("url".into(), Json::String(url));
        }
        _ => return bad("its scheme is unknown"),
    }
    Ok(attrs)
}
