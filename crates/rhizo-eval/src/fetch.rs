//! `builtins.fetchTree`, `fetchGit`, `fetchTarball`, `fetchurl` and
//! `getFlake`. What it takes to get a source is up to [`Sources`]; where it
//! would be in the store follows from its hash.

use crate::flake::Source;
use crate::lock::{Resolved, Update};
use crate::store::{self, context};
use crate::value::{Attr, CtxElem, Value};
use crate::{Error, Eval, Pos, R};
use rhizo_core::evaluated::Content;
use rhizo_core::flake_lock;
use rhizo_core::flake_ref::{self, Attrs};
use rhizo_core::json::Json;
use rhizo_core::{base64, hash};
use std::path::{Path, PathBuf};

/// Gets what an evaluation refers to. An error is for the user.
pub trait Sources: Send + Sync {
    /// The directory (or file) that a locked reference means. Its NAR hash
    /// has been checked.
    fn fetch(&self, locked: &Attrs) -> Result<PathBuf, String>;

    /// Finds out what a reference means that has no NAR hash or no revision,
    /// and gets that. If it has a NAR hash, that has been checked.
    fn resolve(&self, reference: &Attrs, registries: Registries) -> Result<Resolved, String> {
        let _ = registries;
        Err(format!("{} is not locked", show(reference)))
    }

    /// A single file. One with this hash is as good as a new one.
    fn file(&self, url: &str, sha256: Option<&[u8]>) -> Result<PathBuf, String> {
        let _ = sha256;
        Err(format!("cannot get {url}"))
    }
}

/// Which registries count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Registries {
    All,
    /// Not those of the user and the system. A lock file must not depend on
    /// who makes it.
    Global,
}

fn show(attrs: &Attrs) -> String {
    flake_ref::to_url(attrs).unwrap_or_else(|| Json::Object(attrs.clone()).dump())
}

fn failed(e: String) -> Box<Error> {
    Error::with_code("eval.fetch", e)
}

/// Whether it always means the same, as far as anyone can tell.
fn is_locked(attrs: &Attrs) -> bool {
    let by_revision = ["git", "github", "gitlab", "sourcehut", "hg"];
    let kind = attrs.get("type").and_then(Json::as_str).unwrap_or_default();
    attrs.contains_key("narHash") || by_revision.contains(&kind) && attrs.contains_key("rev")
}

/// The address for something that `git clone` takes.
fn git_url(url: &str) -> String {
    let (host, path) = url.split_once(':').unwrap_or(("", url));
    if url.starts_with('/') {
        format!("file://{}", flake_ref::encode(url, "/"))
    } else if url.contains("://") || host.is_empty() || host.contains('/') || host == "file" {
        url.strip_prefix("git+").unwrap_or(url).to_owned()
    } else {
        format!("ssh://{host}/{}", path.trim_start_matches('/'))
    }
}

/// The attributes that a program sees of a source.
pub(crate) fn info(store_path: &str, locked: &Attrs) -> Vec<(&'static str, Value)> {
    let mut set = vec![("outPath", Value::string(store_path, context(CtxElem::Opaque(store_path.into()))))];
    let text = |key: &str| locked.get(key).and_then(Json::as_str);
    let number = |key: &str| locked.get(key).and_then(Json::as_u64);
    for key in ["narHash", "rev", "dirtyRev", "dirtyShortRev"] {
        set.extend(text(key).map(|s| (key, Value::str(s))));
    }
    if let Some(rev) = text("rev") {
        set.push(("shortRev", Value::str(rev.get(..7).unwrap_or(rev))));
    }
    if text("type") == Some("git") {
        set.push(("submodules", Value::Bool(locked.get("submodules") == Some(&Json::Bool(true)))));
    }
    if let Some(n) = number("revCount") {
        set.push(("revCount", Value::Int(n as i64)));
    }
    if let Some(n) = number("lastModified") {
        let (hours, minutes, seconds) = (n / 3600 % 24, n / 60 % 60, n % 60);
        let date = flake_lock::date(n).replace('-', "");
        set.push(("lastModified", Value::Int(n as i64)));
        set.push(("lastModifiedDate", Value::str(format!("{date}{hours:02}{minutes:02}{seconds:02}"))));
    }
    set
}

pub(crate) fn to_value(info: Vec<(&'static str, Value)>) -> Value {
    Value::attrs(info.into_iter().map(|(name, value)| Attr::new(name, value)).collect())
}

impl Eval {
    fn sources(&self, attrs: &Attrs) -> R<&dyn Sources> {
        let missing = || Error::unsupported(format!("to fetch {}", show(attrs)));
        self.options.fetch.as_deref().ok_or_else(missing)
    }

    /// Makes sure that a source is where the evaluator looks for it.
    pub(crate) fn have(&self, store_path: &str, get: impl FnOnce() -> R<PathBuf>) -> R<()> {
        if Path::new(store_path).exists() {
            self.add_origin(store_path, Path::new(store_path));
        } else if !self.has_origin(store_path) {
            self.add_origin(store_path, &get()?);
        }
        Ok(())
    }

    /// The attributes of a flake reference that a program gives.
    pub fn fetch_attrs(&self, v: &Value) -> R<Attrs> {
        let set = self.force_attrs(v, Pos::NONE)?;
        let mut attrs = Attrs::new();
        for a in set.iter() {
            let v = match self.force(&a.value)? {
                Value::Bool(b) => Json::Bool(b),
                Value::Int(n) if n >= 0 => Json::Number(n.to_string()),
                v @ (Value::Str(_) | Value::Path(_)) => Json::String(self.to_text(&v)?),
                v => return Err(self.expected("a string, a Boolean or a positive integer", &v)),
            };
            attrs.insert(a.name.name().to_owned(), v);
        }
        Ok(attrs)
    }

    /// An input of a flake, for which the lock file has all of the answer.
    pub fn fetch_locked(&self, v: &Value) -> R {
        let attrs = self.fetch_attrs(v)?;
        let store_path = flake_lock::store_path(&attrs);
        let store_path = store_path.ok_or_else(|| failed(format!("{} is not locked", show(&attrs))))?;
        let store_path = store_path.to_string();
        self.have(&store_path, || self.sources(&attrs)?.fetch(&attrs).map_err(failed))?;
        Ok(to_value(info(&store_path, &attrs)))
    }

    /// `builtins.fetchTree`, or `fetchGit` if `git`.
    pub fn fetch_tree(&self, v: &Value, git: bool) -> R {
        let who = if git { "fetchGit" } else { "fetchTree" };
        let text = |s: &str| Json::String(s.to_owned());
        let v = self.force(v)?;
        let mut attrs = match &v {
            Value::Attrs(set) if set.get(self.names.to_string).is_none() => self.fetch_attrs(&v)?,
            _ if git => Attrs::from([("url".to_owned(), text(&self.to_text(&v)?))]),
            _ => flake_ref::parse(&self.to_text(&v)?, true).map_err(Error::new)?,
        };
        if git {
            if attrs.insert("type".into(), text("git")).is_some() {
                return Err(Error::new("unexpected argument 'type'"));
            }
            if let Some(url) = attrs.get("url").and_then(Json::as_str).map(git_url) {
                attrs.insert("url".into(), Json::String(url));
            }
            if attrs.get("submodules") != Some(&Json::Bool(true)) {
                attrs.entry("exportIgnore".into()).or_insert(Json::Bool(true));
            }
        } else if !attrs.contains_key("type") {
            return Err(Error::new(format!("argument 'type' is missing in call to '{who}'")));
        } else if attrs["type"].as_str() == Some("git") && matches!(v, Value::Attrs(_)) {
            attrs.entry("shallow".into()).or_insert(Json::Bool(true));
        }
        let name = attrs.remove("name");
        if name.is_some() && !git {
            return Err(Error::new(format!("argument 'name' isn’t supported in call to '{who}'")));
        }
        if self.options.pure && !is_locked(&attrs) {
            let what = show(&attrs);
            let message = format!("in pure evaluation mode, '{who}' doesn't fetch unlocked input '{what}'");
            return Err(Error::with_code("eval.impure", message));
        }
        let found = self.sources(&attrs)?.resolve(&attrs, Registries::Global).map_err(failed)?;
        let name = name.as_ref().and_then(Json::as_str).unwrap_or("source");
        let store_path = flake_lock::store_path_named(name, &found.locked)
            .ok_or_else(|| Error::new(format!("cannot add a source as '{name}'")))?
            .to_string();
        self.add_origin(&store_path, &found.path);
        let mut info = info(&store_path, &found.locked);
        if git {
            // So that programs needn't ask whether something has changed.
            let none = "0".repeat(40);
            let mut or = |name: &'static str, value: Value| {
                if info.iter().all(|(n, _)| *n != name) {
                    info.push((name, value));
                }
            };
            or("shortRev", Value::str(&none[..7]));
            or("rev", Value::str(none));
            or("revCount", Value::Int(0));
        }
        Ok(to_value(info))
    }

    /// `builtins.fetchTarball` if `unpack`, or `fetchurl`.
    pub fn fetch_url(&self, v: &Value, unpack: bool) -> R {
        let who = if unpack { "fetchTarball" } else { "fetchurl" };
        let (mut url, mut name, mut sha256) = (None, None, None);
        match self.force(v)? {
            Value::Attrs(set) => {
                for a in set.iter() {
                    let slot = match a.name.name() {
                        "url" => &mut url,
                        "name" => &mut name,
                        "sha256" => &mut sha256,
                        other => {
                            return Err(Error::new(format!("unsupported argument '{other}' to '{who}'")));
                        }
                    };
                    *slot = Some(self.force_plain(&a.value).map_err(|e| e.at(a.pos))?);
                }
            }
            v => url = Some(self.force_plain(&v)?),
        }
        let mut url = url.ok_or_else(|| Error::new("'url' argument required"))?;
        if let Some(channel) = url.strip_prefix("channel:")
            && unpack
        {
            url = format!("https://channels.nixos.org/{channel}/nixexprs.tar.xz");
        }
        let base = if unpack { "source" } else { url.rsplit('/').next().expect("the last part") };
        let name = name.unwrap_or_else(|| base.to_owned());
        // An empty one is for asking which it should be.
        let wanted = match sha256.as_deref() {
            None => None,
            Some("") => Some(vec![0; 32]),
            Some(hash) => Some(store::parse_hash(hash, Some("sha256"))?.1),
        };
        if wanted.is_none() && self.options.pure {
            let message = format!("in pure evaluation mode, '{who}' requires a 'sha256' argument");
            return Err(Error::with_code("eval.impure", message));
        }
        let mut attrs = Attrs::from([
            ("type".to_owned(), Json::String(if unpack { "tarball" } else { "file" }.into())),
            ("url".to_owned(), Json::String(url.clone())),
        ]);
        if let Some(wanted) = &wanted {
            attrs.insert("narHash".into(), Json::String(format!("sha256-{}", base64::encode(wanted))));
            let object = store::fixed(&name, unpack, wanted)?;
            let store_path = self.to_text(&object)?;
            // Without anyone to get it, at least the path is known.
            if self.options.fetch.is_none() || Path::new(&store_path).exists() || self.has_origin(&store_path)
            {
                self.have(&store_path, || Ok(store_path.clone().into()))?;
                return Ok(object);
            }
        }
        let sources = self.sources(&attrs)?;
        if unpack {
            let (path, hash) = match wanted {
                Some(wanted) => (sources.fetch(&attrs).map_err(failed)?, wanted),
                None => {
                    let found = sources.resolve(&attrs, Registries::Global).map_err(failed)?;
                    let hash = found.locked.get("narHash").and_then(Json::as_str);
                    let hash = hash.ok_or_else(|| failed(format!("{url} has no NAR hash")))?;
                    (found.path, store::parse_hash(hash, Some("sha256"))?.1)
                }
            };
            let object = store::fixed(&name, true, &hash)?;
            self.add_origin(&self.to_text(&object)?, &path);
            return Ok(object);
        }
        let path = sources.file(&url, wanted.as_deref()).map_err(failed)?;
        let text = std::fs::read(&path).map_err(|e| failed(format!("{}: {e}", path.display())))?;
        let hash = hash::sha256(&text);
        if let Some(wanted) = wanted.filter(|wanted| **wanted != hash) {
            let sri = |hash: &[u8]| format!("sha256-{}", base64::encode(hash));
            let (wanted, got) = (sri(&wanted), sri(&hash));
            let message =
                format!("{url} has another hash than it should:\n  specified: {wanted}\n  got:       {got}");
            return Err(failed(message));
        }
        let object = store::fixed(&name, false, &hash)?;
        let store_path = self.to_text(&object)?;
        self.add_origin(&store_path, &path);
        self.add_file(&store_path, Content::File { text, recursive: false });
        Ok(object)
    }

    /// `builtins.getFlake`
    pub fn get_flake(&self, v: &Value) -> R {
        let v = self.force(v)?;
        let reference = self.to_text(&v)?;
        let mut attrs = match v {
            Value::Path(_) => flake_ref::parse(&format!("path:{reference}"), true),
            _ => flake_ref::parse(&reference, true),
        }
        .map_err(Error::new)?;
        let dir = attrs.remove("dir").and_then(|dir| dir.as_str().map(str::to_owned));
        if self.options.pure && !is_locked(&attrs) {
            let message = format!(
                "cannot call 'getFlake' on unlocked flake reference '{reference}' (use --impure to override)"
            );
            return Err(Error::with_code("eval.impure", message));
        }
        let sources = self.sources(&attrs)?;
        let found = sources.resolve(&attrs, Registries::All).map_err(failed)?;
        let dir = dir.or(found.dir.clone()).unwrap_or_default();
        let found = self.complete(found, &dir, &|attrs| sources.resolve(attrs, Registries::All))?;
        let store_path = flake_lock::store_path(&found.locked)
            .ok_or_else(|| failed(format!("{reference} has no NAR hash")))?
            .to_string();
        let source = Source { store_path, path: found.path, locked: found.locked };
        let lock = match std::fs::read_to_string(source.path.join(&dir).join("flake.lock")) {
            Ok(text) => Some(text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(failed(format!("the lock file of {reference}: {e}"))),
        };
        match self.flake(&source, &dir, lock.as_deref()) {
            // As in Nix, inputs that aren't locked are what they are now.
            Err(e) if e.code == "eval.flake-lock" && !self.options.pure => {
                let old = lock.as_deref().map(flake_lock::LockFile::parse).transpose();
                let old = old.map_err(|e| Error::with_code("eval.flake-lock", e.to_string()))?;
                let resolve = |attrs: &Attrs| sources.resolve(attrs, Registries::Global);
                let now = self.lock(&source, &dir, old.as_ref(), &Update::default(), Some(&resolve))?;
                self.flake(&source, &dir, Some(&now.lock.show()))
            }
            flake => flake,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::git_url;

    #[test]
    fn git_urls() {
        for (given, url) in [
            ("/a/b c", "file:///a/b%20c"),
            ("git@example.org:a/b", "ssh://git@example.org/a/b"),
            ("example.org:/a", "ssh://example.org/a"),
            ("git+https://example.org/a", "https://example.org/a"),
            ("file:///a", "file:///a"),
        ] {
            assert_eq!(git_url(given), url);
        }
    }
}
