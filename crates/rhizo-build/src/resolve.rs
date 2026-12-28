//! What a flake reference means now: `nixpkgs` through the registries, a
//! branch as its last commit, a channel as the release it redirects to.
//!
//! As with Nix, an answer counts for an hour, and an old one still does if
//! there is no network.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use rhizo_cache::Client;
use rhizo_core::flake_ref::{self, Attrs};
use rhizo_core::json::{self, Json};
use rhizo_core::{hash, nixbase32};
pub use rhizo_eval::Registries;

use crate::{BuildError, git, source, tokens};

const REGISTRY: &str = "https://channels.nixos.org/flake-registry.json";
const FRESH: Duration = Duration::from_secs(3600);

/// A reference that always means the same source, and that source.
#[derive(Debug, Clone, PartialEq)]
pub struct Locked {
    pub locked: Attrs,
    pub path: PathBuf,
    /// Where the registries say that the flake is in it.
    pub dir: Option<String>,
}

fn text<'a>(attrs: &'a Attrs, key: &str) -> Option<&'a str> {
    attrs.get(key).and_then(Json::as_str)
}

fn show(attrs: &Attrs) -> String {
    flake_ref::to_url(attrs).unwrap_or_else(|| Json::Object(attrs.clone()).dump())
}

fn set(attrs: &mut Attrs, key: &str, value: impl Into<String>) {
    attrs.insert(key.to_owned(), Json::String(value.into()));
}

/// Finds out what `attrs` means, and gets it into `dir` (see
/// [`source::directory`]).
pub fn lock(attrs: &Attrs, which: Registries, dir: &Path) -> Result<Locked, BuildError> {
    let mut direct = attrs.clone();
    direct.remove("dir");
    let mut place = None;
    if text(attrs, "type") == Some("indirect") {
        (direct, place) = look_up(direct, &registries(which, dir)?)?;
    }
    let wanted = direct.remove("narHash");
    let is_here = match text(&direct, "type") {
        Some("path") => true,
        Some("git") => source::is_checkout(&direct),
        _ => false,
    };
    let (locked, path) = if is_here { source::local(&direct, dir)? } else { cached(&direct, dir)? };
    if let Some(wanted) = wanted.as_ref().and_then(Json::as_str)
        && text(&locked, "narHash") != Some(wanted)
    {
        let is = text(&locked, "narHash").unwrap_or_default();
        return Err(BuildError::Host(format!("{}: its NAR hash is {is}, not {wanted}", show(attrs))));
    }
    Ok(Locked { locked, path, dir: place })
}

/// The file for the answer to `attrs`.
fn record(attrs: &Attrs, dir: &Path) -> PathBuf {
    let key = nixbase32::encode(&hash::sha256(Json::Object(attrs.clone()).dump()));
    dir.join(format!("{key}.json"))
}

fn is_fresh(file: &Path) -> bool {
    let changed = fs::metadata(file).and_then(|m| m.modified());
    changed.is_ok_and(|t| SystemTime::now().duration_since(t).is_ok_and(|age| age < FRESH))
}

/// Replaces a file at once, so that nobody reads half of it.
fn write(file: &Path, text: &str) -> Result<(), BuildError> {
    let new = file.with_extension(format!("tmp-{}", std::process::id()));
    fs::create_dir_all(file.parent().expect("a file in a directory"))?;
    fs::write(&new, text)?;
    Ok(fs::rename(&new, file)?)
}

fn cached(attrs: &Attrs, dir: &Path) -> Result<(Attrs, PathBuf), BuildError> {
    let file = record(attrs, dir);
    let before = fs::read_to_string(&file).ok().and_then(|t| json::parse(&t).ok()?.as_object().cloned());
    // A commit stays what it is.
    let is_locked = text(attrs, "rev").is_some() && text(attrs, "type") != Some("tarball");
    if let Some(locked) = &before
        && (is_locked || is_fresh(&file))
        && let Ok(path) = source::fetch(locked, dir)
    {
        return Ok((locked.clone(), path));
    }
    match now(attrs, before.as_ref(), dir) {
        Ok((locked, path)) => {
            write(&file, &Json::Object(locked.clone()).dump())?;
            Ok((locked, path))
        }
        Err(e @ (BuildError::Unsupported(_) | BuildError::Usage(_))) => Err(e),
        Err(e) => match before.and_then(|locked| Some((source::fetch(&locked, dir).ok()?, locked))) {
            Some((path, locked)) => {
                eprintln!("rhizo: using what {} was before: {e}", show(attrs));
                Ok((locked, path))
            }
            None => Err(e),
        },
    }
}

/// Asks where the source is about it.
fn now(attrs: &Attrs, before: Option<&Attrs>, dir: &Path) -> Result<(Attrs, PathBuf), BuildError> {
    let mut locked = attrs.clone();
    match text(attrs, "type") {
        Some(kind @ ("github" | "gitlab" | "sourcehut")) => {
            if text(attrs, "rev").is_none() {
                if let Some(token) = tokens::authorization(attrs)
                    && let Some(rev) = tokens::revision(attrs, &token)?
                {
                    locked.remove("ref");
                    set(&mut locked, "rev", rev);
                    return cached(&locked, dir);
                }
                let missing = || BuildError::Usage(format!("{} has no owner or repo", show(attrs)));
                let (owner, repo) = text(attrs, "owner").zip(text(attrs, "repo")).ok_or_else(missing)?;
                let host = text(attrs, "host").unwrap_or(match kind {
                    "github" => "github.com",
                    "gitlab" => "gitlab.com",
                    _ => "git.sr.ht",
                });
                // GitLab has groups in groups, as `a%2Fb`.
                let (owner, repo) = (flake_ref::encode(owner, "~/%"), flake_ref::encode(repo, ""));
                let url = format!("https://{host}/{}/{repo}", owner.replace("%2F", "/").replace("%2f", "/"));
                let (_, rev) = remote_ref(&url, text(attrs, "ref"))?;
                locked.remove("ref");
                set(&mut locked, "rev", rev);
                return cached(&locked, dir);
            }
            // The commit says which files it has, also if a branch is named.
            locked.remove("ref");
            source::get(&locked, dir)
        }
        Some("tarball") => {
            let url = text(attrs, "url").unwrap_or_default();
            let (link, body) = client().get_with_link(url)?;
            if let Some(link) = link {
                let unusable = |e| BuildError::Host(format!("{url} links to {link:?}: {e}"));
                locked = flake_ref::parse(&link, true).map_err(unusable)?;
                if text(&locked, "type") != Some("tarball") {
                    return Err(unusable("it is not a tarball".into()));
                }
                if let Some(before) = before
                    && locked.iter().all(|(key, value)| before.get(key) == Some(value))
                    && let Ok(path) = source::fetch(before, dir)
                {
                    return Ok((before.clone(), path));
                }
            }
            source::get_from(body, &locked, dir)
        }
        Some("file") => source::get(&locked, dir),
        Some("git") => {
            let url = text(attrs, "url").unwrap_or_default();
            let (name, rev) = match text(attrs, "rev") {
                // As Nix does since 2.36. Before, it asked for the default branch.
                Some(rev) => ("HEAD".to_owned(), rev.to_owned()),
                None => remote_ref(url, text(attrs, "ref"))?,
            };
            if text(attrs, "ref").is_none() {
                set(&mut locked, "ref", name);
            }
            set(&mut locked, "rev", rev);
            source::get(&locked, dir)
        }
        kind => Err(BuildError::Unsupported(format!("locking flake references of type {kind:?}"))),
    }
}

/// The full name of a branch or tag of a Git repository, or of its default
/// branch, and the commit it is at.
fn remote_ref(url: &str, name: Option<&str>) -> Result<(String, String), BuildError> {
    let name = name.unwrap_or("HEAD");
    let names = match name {
        "HEAD" => vec![name.to_owned()],
        _ if name.starts_with("refs/") => vec![name.to_owned()],
        _ => vec![format!("refs/heads/{name}"), format!("refs/tags/{name}")],
    };
    // A tag can be an object of its own, that says for which commit it is.
    let peeled = names.iter().map(|n| format!("{n}^{{}}"));
    let patterns: Vec<String> = names.iter().cloned().chain(peeled).collect();
    let mut args = vec!["ls-remote", "--symref", "--end-of-options", url];
    args.extend(patterns.iter().map(String::as_str));
    let out = git::git(&args, Path::new("/"))?;
    let out = String::from_utf8_lossy(&out);
    let lines: Vec<(&str, &str)> = out.lines().filter_map(|l| l.split_once('\t')).collect();
    let get = |name: &str| lines.iter().find(|(v, n)| *n == name && !v.starts_with("ref: ")).map(|(v, _)| *v);
    let Some((found, rev)) = names.iter().find_map(|n| Some((n, get(&format!("{n}^{{}}")).or(get(n))?)))
    else {
        return Err(BuildError::Usage(format!("{url} has no branch or tag {name:?}")));
    };
    let branch = lines.iter().find_map(|(v, n)| (n == found).then(|| v.strip_prefix("ref: "))?);
    Ok((branch.unwrap_or(found).to_owned(), rev.to_owned()))
}

/// An entry of a registry.
#[derive(Debug)]
struct Entry {
    from: Attrs,
    to: Attrs,
    exact: bool,
}

fn parse_registry(text: &str) -> Option<Vec<Entry>> {
    let json = json::parse(text).ok()?;
    if json.get("version").and_then(Json::as_u64) != Some(2) {
        return None;
    }
    let entry = |e: &Json| {
        let attrs = |key: &str| e.get(key).and_then(Json::as_object).cloned();
        Some(Entry {
            from: attrs("from")?,
            to: attrs("to")?,
            exact: e.get("exact") == Some(&Json::Bool(true)),
        })
    };
    json.get("flakes")?.as_array()?.iter().map(entry).collect()
}

/// The entries of the user, the system and the network, in that order.
fn registries(which: Registries, dir: &Path) -> Result<Vec<Entry>, BuildError> {
    let mut entries = Vec::new();
    let mut read = |file: &Path| {
        if let Ok(text) = fs::read_to_string(file) {
            match parse_registry(&text) {
                Some(more) => entries.extend(more),
                None => eprintln!("rhizo: {} is not a flake registry", file.display()),
            }
        }
    };
    let (system, user) = config_dirs();
    if which == Registries::All {
        user.iter().for_each(|dir| read(&dir.join("registry.json")));
        read(&system.join("registry.json"));
    }
    let global = setting("flake-registry").unwrap_or_else(|| REGISTRY.to_owned());
    if global.starts_with('/') {
        read(Path::new(&global));
    } else if !global.is_empty() {
        let file = dir.join("flake-registry.json");
        if !is_fresh(&file)
            && let Err(e) = download(&global, &file)
        {
            if !file.exists() {
                return Err(e);
            }
            eprintln!("rhizo: using an old flake registry: {e}");
        }
        read(&file);
    }
    Ok(entries)
}

/// A file, from `dir` if it is new enough or has the wanted hash.
pub fn file(url: &str, sha256: Option<&[u8]>, dir: &Path) -> Result<PathBuf, BuildError> {
    let kept = dir.join(format!("file-{}", nixbase32::encode(&hash::sha256(url))));
    let is_wanted = match sha256 {
        Some(wanted) => fs::read(&kept).is_ok_and(|text| hash::sha256(text)[..] == *wanted),
        None => is_fresh(&kept),
    };
    if is_wanted {
        return Ok(kept);
    }
    let missing = || BuildError::Host(format!("there is no {url}"));
    let mut body = client().get(url)?.ok_or_else(missing)?;
    let new = kept.with_extension(format!("tmp-{}", std::process::id()));
    fs::create_dir_all(dir)?;
    std::io::copy(&mut body, &mut fs::File::create(&new)?)?;
    fs::rename(&new, &kept)?;
    Ok(kept)
}

fn download(url: &str, file: &Path) -> Result<(), BuildError> {
    let missing = || BuildError::Host(format!("there is no {url}"));
    let text = std::io::read_to_string(client().get(url)?.ok_or_else(missing)?)?;
    if parse_registry(&text).is_none() {
        return Err(BuildError::Host(format!("{url} is not a flake registry")));
    }
    write(file, &text)
}

/// Follows the registries, and gives also the `dir` that they name.
fn look_up(mut attrs: Attrs, entries: &[Entry]) -> Result<(Attrs, Option<String>), BuildError> {
    let mut dir = None;
    let original = show(&attrs);
    'next: for _ in 0..100 {
        for entry in entries {
            let mut bare = attrs.clone();
            bare.remove("ref");
            bare.remove("rev");
            if entry.from != attrs && (entry.exact || entry.from != bare) {
                continue;
            }
            let mut to = entry.to.clone();
            if !entry.exact {
                let mut given = attrs;
                given.retain(|key, _| matches!(key.as_str(), "ref" | "rev") && !entry.from.contains_key(key));
                apply(&mut to, given)?;
            }
            dir = to.remove("dir").and_then(|dir| dir.as_str().map(str::to_owned));
            attrs = to;
            continue 'next;
        }
        if text(&attrs, "type") == Some("indirect") {
            return Err(BuildError::Usage(format!("{original} is not in the flake registries")));
        }
        return Ok((attrs, dir));
    }
    Err(BuildError::Usage(format!("the flake registries have a cycle for {original}")))
}

/// Puts the branch or commit that a reference named into where it leads.
fn apply(to: &mut Attrs, given: Attrs) -> Result<(), BuildError> {
    if given.is_empty() {
        return Ok(());
    }
    match text(to, "type") {
        Some("indirect" | "git") => {}
        // These have one or the other.
        Some("github" | "gitlab" | "sourcehut") if given.len() == 1 => {
            to.remove("ref");
            to.remove("rev");
        }
        _ => {
            let given = Json::Object(given).dump();
            return Err(BuildError::Usage(format!("{} cannot have {given}", show(to))));
        }
    }
    to.extend(given);
    Ok(())
}

/// Where Nix has its configuration: the system's, and the user's.
fn config_dirs() -> (PathBuf, Option<PathBuf>) {
    let var = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    let user = var("NIX_CONFIG_HOME")
        .or_else(|| Some(var("XDG_CONFIG_HOME")?.join("nix")))
        .or_else(|| Some(var("HOME")?.join(".config/nix")));
    (var("NIX_CONF_DIR").unwrap_or_else(|| "/etc/nix".into()), user)
}

/// For downloads, with the names and passwords that Nix would use.
pub fn client() -> Client {
    let file = setting("netrc-file").map_or_else(|| config_dirs().0.join("netrc"), PathBuf::from);
    fs::read_to_string(file).map_or_else(|_| Client::default(), |text| Client::with_netrc(&text))
}

/// A setting from Nix's configuration files, unless none has it.
pub(crate) fn setting(name: &str) -> Option<String> {
    let (system, user) = config_dirs();
    let mut value = None;
    read_settings(&system.join("nix.conf"), name, &mut value);
    if let Some(files) = std::env::var_os("NIX_USER_CONF_FILES") {
        let files: Vec<PathBuf> = std::env::split_paths(&files).collect();
        files.iter().rev().for_each(|file| read_settings(file, name, &mut value));
    } else if let Some(user) = user {
        read_settings(&user.join("nix.conf"), name, &mut value);
    }
    if let Ok(text) = std::env::var("NIX_CONFIG") {
        settings_in(&text, Path::new("/"), name, &mut value);
    }
    value
}

fn read_settings(file: &Path, name: &str, value: &mut Option<String>) {
    if let Ok(text) = fs::read_to_string(file) {
        settings_in(&text, file.parent().unwrap_or(Path::new("/")), name, value);
    }
}

fn settings_in(text: &str, dir: &Path, name: &str, value: &mut Option<String>) {
    for line in text.lines() {
        let words: Vec<&str> = line.split('#').next().unwrap_or_default().split_whitespace().collect();
        match words[..] {
            ["include" | "!include", file] => read_settings(&dir.join(file), name, value),
            [key, "=", ref words @ ..] if key == name => *value = Some(words.join(" ")),
            [key, "=", ref words @ ..] if key.strip_prefix("extra-") == Some(name) => {
                *value = Some([value.as_deref().unwrap_or_default(), &words.join(" ")].join(" "));
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn attrs(text: &str) -> Attrs {
        flake_ref::parse(text, true).unwrap()
    }

    #[test]
    fn registries_are_followed() {
        let entries = parse_registry(
            r#"{ "version": 2, "flakes": [
                { "from": { "type": "indirect", "id": "a" }, "to": { "type": "github", "owner": "o", "repo": "a" } },
                { "from": { "type": "indirect", "id": "b" }, "to": { "type": "indirect", "id": "a", "ref": "main" } },
                { "from": { "type": "indirect", "id": "c" }, "exact": true,
                  "to": { "type": "tarball", "url": "https://example.org/c.tar.gz" } },
                { "from": { "type": "indirect", "id": "d" }, "to": { "type": "path", "path": "/d", "dir": "sub" } },
                { "from": { "type": "indirect", "id": "loop" }, "to": { "type": "indirect", "id": "loop" } },
                { "from": { "type": "github", "owner": "o", "repo": "moved" }, "to": { "type": "github", "owner": "o", "repo": "a" } }
            ] }"#,
        )
        .unwrap();
        let to = |from: &str| look_up(attrs(from), &entries).map(|(attrs, dir)| (show(&attrs), dir));
        let ok = |from: &str| to(from).unwrap();
        assert_eq!(ok("a"), ("github:o/a".into(), None));
        assert_eq!(ok("a/dev"), ("github:o/a/dev".into(), None));
        assert_eq!(ok("b"), ("github:o/a/main".into(), None));
        assert_eq!(ok("b/dev"), ("github:o/a/dev".into(), None));
        assert_eq!(ok("c"), ("https://example.org/c.tar.gz".into(), None));
        assert_eq!(ok("d"), ("path:/d".into(), Some("sub".into())));
        assert_eq!(ok("github:o/moved/x"), ("github:o/a/x".into(), None));
        for (from, why) in [("c/dev", "not in"), ("d/dev", "cannot have"), ("e", "not in"), ("loop", "cycle")]
        {
            let e = to(from).unwrap_err().to_string();
            assert!(e.contains(why), "{from}: {e}");
        }
    }

    #[test]
    fn settings_come_from_nix_conf() {
        let get = |text: &str| {
            let mut value = None;
            settings_in(text, Path::new("/nonexistent"), "flake-registry", &mut value);
            value
        };
        assert_eq!(get("a = b\nflake-registry = https://x # why\n!include y"), Some("https://x".into()));
        assert_eq!(get("flake-registry ="), Some(String::new()));
        assert_eq!(get("# flake-registry = x\nflake-registry-b = y"), None);
        assert_eq!(get("flake-registry = x\nextra-flake-registry = y z"), Some("x y z".into()));
    }
}
