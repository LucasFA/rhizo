//! Getting the source that a locked flake reference means: from GitHub and
//! the like, a tarball, a Git repository or a directory.
//!
//! What it gets has to have the NAR hash of the lock, so nothing that comes
//! from the network is trusted. Sources are kept, by their store path, in
//! `~/.cache/rhizo/sources`.

use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use rhizo_cache::{Body, CacheError, Client, decompress, tar, zip};
use rhizo_core::flake_ref::{self, Attrs};
use rhizo_core::json::Json;
use rhizo_core::{base64, flake_lock, nar};

use crate::clean::mark_used;
use crate::git::{self, Commit, With};
use crate::resolve::{self, Registries};
use crate::{BuildError, tokens};

/// Where sources are kept: `~/.cache/rhizo/sources`.
pub fn directory() -> Result<PathBuf, BuildError> {
    crate::cache_dir("sources")
}

/// A place in `dir` for something unfinished, removed when dropped.
pub(crate) struct Scratch(pub PathBuf);

impl Scratch {
    pub fn new(dir: &Path) -> io::Result<Scratch> {
        static COUNT: AtomicUsize = AtomicUsize::new(0);
        let n = COUNT.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!(".tmp-{}-{n}", std::process::id()));
        nar::remove_tree(&path)?;
        fs::create_dir_all(&path)?;
        Ok(Scratch(path))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = nar::remove_tree(&self.0);
    }
}

/// The source for `locked`, from `dir` or else from where it says.
pub fn fetch(locked: &Attrs, dir: &Path) -> Result<PathBuf, BuildError> {
    let name = || flake_ref::to_url(locked).unwrap_or_else(|| Json::Object(locked.clone()).dump());
    let failed = |what: String| BuildError::Host(format!("{}: {what}", name()));
    let wanted = locked.get("narHash").and_then(Json::as_str);
    let digest = wanted.and_then(|h| base64::decode_lenient(h.strip_prefix("sha256-")?));
    let (Some(store_path), Some(digest)) = (flake_lock::store_path(locked), digest) else {
        return Err(failed("it has no SHA-256 NAR hash".into()));
    };
    let kept = dir.join(store_path.base_name());
    if fs::symlink_metadata(&kept).is_ok() {
        mark_used(&kept);
        return Ok(kept);
    }
    let check = |path: &Path| match nar::hash_path(path)?.0 {
        hash if hash[..] == digest[..] => Ok(()),
        hash => {
            let hash = base64::encode(&hash);
            Err(failed(format!("its NAR hash is sha256-{hash}, not {}", wanted.unwrap_or_default())))
        }
    };

    let text = |key: &str| locked.get(key).and_then(Json::as_str);
    let need = |key: &str| text(key).ok_or_else(|| failed(format!("it has no '{key}'")));
    if text("type") == Some("path") {
        let path = PathBuf::from(need("path")?);
        check(&path)?;
        return Ok(path);
    }
    let scratch = Scratch::new(dir)?;
    let tree = scratch.0.join("source");
    download(locked, &scratch.0, &tree)?;
    check(&tree)?;
    keep(&tree, &kept)
}

/// Gets the source for a reference that names a commit, or an address, but
/// has no NAR hash yet. Gives it with the hash and the like.
pub fn get(attrs: &Attrs, dir: &Path) -> Result<(Attrs, PathBuf), BuildError> {
    let scratch = Scratch::new(dir)?;
    let tree = scratch.0.join("source");
    let time = download(attrs, &scratch.0, &tree)?;
    let mut locked = attrs.clone();
    let text = |key: &str| attrs.get(key).and_then(Json::as_str);
    if let (Some("git"), Some(url), Some(rev)) = (text("type"), text("url"), text("rev")) {
        let shallow = attrs.get("shallow") == Some(&Json::Bool(true));
        let (time, count) = git::history(url, text("ref"), rev, shallow, &scratch.0)?;
        locked.entry("lastModified".into()).or_insert(Json::Number(time));
        if let Some(count) = count {
            locked.entry("revCount".into()).or_insert(Json::Number(count));
        }
    }
    add(locked, time, &tree, dir)
}

/// As `get`, from a tarball that is being downloaded.
pub fn get_from(body: Body, attrs: &Attrs, dir: &Path) -> Result<(Attrs, PathBuf), BuildError> {
    let scratch = Scratch::new(dir)?;
    let tree = scratch.0.join("source");
    let time = unpack(body, &scratch.0, &tree)?;
    add(attrs.clone(), Some(time), &tree, dir)
}

fn add(
    mut locked: Attrs,
    time: Option<u64>,
    tree: &Path,
    dir: &Path,
) -> Result<(Attrs, PathBuf), BuildError> {
    if let Some(time) = time.filter(|t| *t > 0) {
        locked.entry("lastModified".into()).or_insert(Json::Number(time.to_string()));
    }
    let hash = base64::encode(&nar::hash_path(tree)?.0);
    locked.insert("narHash".into(), Json::String(format!("sha256-{hash}")));
    let store_path = flake_lock::store_path(&locked).expect("it has a NAR hash");
    let path = keep(tree, &dir.join(store_path.base_name()))?;
    Ok((locked, path))
}

fn keep(tree: &Path, kept: &Path) -> Result<PathBuf, BuildError> {
    // Another process may have been faster.
    match fs::rename(tree, kept) {
        Err(e) if fs::symlink_metadata(kept).is_err() => Err(e.into()),
        _ => Ok(kept.to_owned()),
    }
}

/// Downloads to `tree`, and gives the time of the last change if the files
/// say so.
fn download(locked: &Attrs, scratch: &Path, tree: &Path) -> Result<Option<u64>, BuildError> {
    let name = || flake_ref::to_url(locked).unwrap_or_else(|| Json::Object(locked.clone()).dump());
    let failed = |what: String| BuildError::Host(format!("{}: {what}", name()));
    let text = |key: &str| locked.get(key).and_then(Json::as_str);
    let need = |key: &str| text(key).ok_or_else(|| failed(format!("it has no '{key}'")));
    let path = |key: &str| need(key).map(|s| flake_ref::encode(s, ""));
    let token = tokens::authorization(locked);
    let url = match need("type")? {
        "github" => match text("host").unwrap_or("github.com") {
            // Without a token, the API soon has enough of us.
            "github.com" if token.is_none() => {
                format!(
                    "https://github.com/{}/{}/archive/{}.tar.gz",
                    path("owner")?,
                    path("repo")?,
                    path("rev")?
                )
            }
            host => format!(
                "{}/repos/{}/{}/tarball/{}",
                tokens::github_api(host),
                path("owner")?,
                path("repo")?,
                path("rev")?
            ),
        },
        "gitlab" => format!(
            "https://{}/api/v4/projects/{}%2F{}/repository/archive.tar.gz?sha={}",
            text("host").unwrap_or("gitlab.com"),
            path("owner")?,
            path("repo")?,
            path("rev")?
        ),
        "sourcehut" => format!(
            "https://{}/{}/{}/archive/{}.tar.gz",
            text("host").unwrap_or("git.sr.ht"),
            flake_ref::encode(need("owner")?, "~"),
            path("repo")?,
            path("rev")?
        ),
        "tarball" | "file" => need("url")?.to_owned(),
        "git" => {
            supported(locked)?;
            let commit = Commit { url: need("url")?, name: text("ref"), rev: need("rev")? };
            git::fetch(&commit, scratch, tree, With::of(locked))?;
            return Ok(None);
        }
        kind => return Err(BuildError::Unsupported(format!("flake inputs of type {kind:?}"))),
    };
    let missing = || {
        // They don't say that a repository is private.
        let may_be_private = matches!(text("type"), Some("github" | "gitlab" | "sourcehut"));
        let hint =
            if may_be_private { ", or not without an access token (access-tokens in nix.conf)" } else { "" };
        CacheError::Http { url: url.clone(), reason: format!("not found{hint}") }
    };
    let mut body = Client::default().get_with(&url, token.as_deref())?.ok_or_else(missing)?;
    if text("type") == Some("file") {
        io::copy(&mut body, &mut fs::File::create_new(tree)?)?;
        return Ok(None);
    }
    unpack(body, scratch, tree).map(Some).map_err(|e| failed(format!("cannot unpack it: {e}")))
}

/// Unpacks a zip file, or a tar file with any compression. If all of it is in a single
/// directory, that is the source.
fn unpack(mut from: Body, scratch: &Path, tree: &Path) -> Result<u64, BuildError> {
    let mut start = Vec::new();
    (&mut from).take(6).read_to_end(&mut start)?;
    let compression = match &start[..] {
        [0x1f, 0x8b, ..] => "gzip",
        [0x28, 0xb5, 0x2f, 0xfd, ..] => "zstd",
        [0xfd, b'7', b'z', b'X', b'Z', 0] => "xz",
        [b'B', b'Z', b'h', ..] => "bzip2",
        [b'P', b'K', 3, 4, ..] => "zip",
        _ => "none",
    };
    let all = scratch.join("all");
    fs::create_dir(&all)?;
    let mut from = io::Cursor::new(start).chain(from);
    let time = if compression == "zip" {
        let mut contents = Vec::new();
        from.read_to_end(&mut contents)?;
        zip::unpack(&contents, &all)?
    } else {
        tar::unpack(decompress(compression, Box::new(from))?, &all)?
    };
    let mut entries = fs::read_dir(&all)?;
    let single = match (entries.next().transpose()?, entries.next()) {
        (Some(only), None) if only.file_type()?.is_dir() => only.path(),
        _ => all,
    };
    fs::rename(single, tree)?;
    Ok(time)
}

/// Refuses a Git reference that asks for more than this can do. Above all, a
/// signature that isn't checked must not look as if it was.
fn supported(attrs: &Attrs) -> Result<(), BuildError> {
    let is_set = |key: &str| attrs.get(key) == Some(&Json::Bool(true));
    let what = || flake_ref::to_url(attrs).unwrap_or_else(|| Json::Object(attrs.clone()).dump());
    if is_set("exportIgnore") && is_set("submodules") {
        // Nix refuses it too.
        return Err(BuildError::Usage(format!("{}: exportIgnore and submodules exclude each other", what())));
    }
    match ["lfs", "verifyCommit"].iter().find(|key| is_set(key)) {
        Some(key) => Err(BuildError::Unsupported(format!("'{key}', for {}", what()))),
        None => Ok(()),
    }
}

/// A flake's source, and where the flake is in it.
pub struct Flake {
    /// Where the source is now. Nix would have it at `store_path`.
    pub path: PathBuf,
    pub store_path: String,
    /// Its locked reference. Uncommitted changes and directories have one
    /// that names no revision.
    pub locked: Attrs,
    pub dir: String,
    /// The directory that has its `flake.nix`, if it is on this computer and
    /// can be changed there.
    pub here: Option<PathBuf>,
    /// Keeps a copy of uncommitted files as long as it is needed.
    _copy: Option<Scratch>,
}

impl Flake {
    /// One that was found before, by another process.
    pub(crate) fn known(path: PathBuf, store_path: String, locked: Attrs, dir: String) -> Flake {
        Flake { path, store_path, locked, dir, here: None, _copy: None }
    }
}

/// Finds the flake that a reference (without fragment) means, with the
/// submodules if it wants them.
pub fn find(flake_ref: &str, sources: &Path) -> Result<Flake, BuildError> {
    let mut flake = find_as_is(flake_ref, sources)?;
    let text = fs::read_to_string(flake.path.join(&flake.dir).join("flake.nix"))?;
    if !text.contains("self") {
        return Ok(flake);
    }
    let options = rhizo_eval::Options { pure: true, ..Default::default() };
    let about = rhizo_eval::run(options, |eval| {
        let (store_path, path, locked) = (flake.store_path.clone(), flake.path.clone(), flake.locked.clone());
        let about = eval.about_self(&rhizo_eval::Source { store_path, path, locked }, &flake.dir);
        about.map_err(|e| BuildError::Eval { code: e.code, message: eval.explain(&e) })
    })?;
    let Some(mut attrs) = rhizo_eval::again(&flake.locked, about) else { return Ok(flake) };
    if attrs.get("type").and_then(Json::as_str) != Some("git") {
        flake.locked = attrs;
        return Ok(flake);
    }
    // As in Nix, changes in nothing but submodules don't count here: without
    // them it was the last commit, and so it is now.
    if flake.here.is_some() && !attrs.contains_key("rev") {
        attrs.remove("ref");
        let url = attrs.get("url").and_then(Json::as_str).unwrap_or_default().to_owned();
        return from_repository(Path::new(url.trim_start_matches("file://")), &attrs, &flake.dir, sources);
    }
    let found = resolve::lock(&attrs, Registries::All, sources)?;
    let store_path = flake_lock::store_path(&found.locked).expect("it is locked").to_string();
    Ok(Flake { path: found.path, store_path, locked: found.locked, ..flake })
}

fn find_as_is(flake_ref: &str, sources: &Path) -> Result<Flake, BuildError> {
    let attrs = flake_ref::parse(flake_ref, true).map_err(BuildError::Usage)?;
    let text = |key: &str| attrs.get(key).and_then(Json::as_str);
    let dir = text("dir").unwrap_or_default();
    let has_scheme = flake_ref.starts_with("path:");
    match text("type") {
        Some("path") if has_scheme => from_directory(Path::new(text("path").unwrap_or_default()), dir),
        Some("path") => {
            let start = fs::canonicalize(text("path").filter(|p| !p.is_empty()).unwrap_or("."));
            let start = start.map_err(|e| BuildError::Usage(format!("{flake_ref}: {e}")))?;
            let missing =
                || BuildError::Usage(format!("{flake_ref}: no flake.nix there or in a directory above"));
            let flake = start.ancestors().find(|p| p.join("flake.nix").exists()).ok_or_else(missing)?;
            let Some(repo) = flake.ancestors().find(|p| p.join(".git").exists()) else {
                return from_directory(flake, dir);
            };
            let inside = flake.strip_prefix(repo).expect("an ancestor").to_string_lossy();
            match (&*inside, dir) {
                (dir, "") | ("", dir) => from_repository(repo, &Attrs::new(), dir, sources),
                _ => Err(BuildError::Usage(format!("{flake_ref}: 'dir' has no meaning there"))),
            }
        }
        Some("git")
            if flake_ref.starts_with("git+file://")
                && !["ref", "rev"].iter().any(|k| attrs.contains_key(*k)) =>
        {
            let url = text("url").unwrap_or_default();
            from_repository(Path::new(url.trim_start_matches("file://")), &attrs, dir, sources)
        }
        _ => match resolve::lock(&attrs, Registries::All, sources) {
            Ok(found) => {
                let store_path = flake_lock::store_path(&found.locked).expect("it is locked").to_string();
                let dir = found.dir.unwrap_or_else(|| dir.to_owned());
                if !found.path.join(&dir).join("flake.nix").exists() {
                    return Err(BuildError::Usage(format!("{flake_ref} has no flake.nix")));
                }
                Ok(Flake { path: found.path, store_path, locked: found.locked, dir, here: None, _copy: None })
            }
            Err(BuildError::Unsupported(what)) => {
                eprintln!("rhizo: leaving {flake_ref} to nix: {what}");
                let (path, locked) = crate::host::flake_source(flake_ref)?;
                let dir = locked.get("dir").and_then(Json::as_str).unwrap_or(dir).to_owned();
                Ok(Flake {
                    store_path: path.clone(),
                    path: path.into(),
                    locked,
                    dir,
                    here: None,
                    _copy: None,
                })
            }
            Err(e) => Err(e),
        },
    }
}

/// Whether a Git reference means the files that are checked out.
pub(crate) fn is_checkout(attrs: &Attrs) -> bool {
    let url = attrs.get("url").and_then(Json::as_str).unwrap_or_default();
    let path = url.strip_prefix("file://").map(Path::new);
    path.is_some_and(|path| path.join(".git").exists())
        && !attrs.contains_key("ref")
        && !attrs.contains_key("rev")
}

/// Copies the files that are checked out, as `attrs` wants them.
fn checked_out(repo: &Path, attrs: &Attrs, dir: &Path) -> Result<(Attrs, Scratch), BuildError> {
    supported(attrs)?;
    let (mut locked, scratch) = git::checked_out(repo, dir, With::of(attrs))?;
    for (key, value) in attrs.iter().filter(|(key, _)| *key != "dir") {
        locked.entry(key.clone()).or_insert_with(|| value.clone());
    }
    if attrs.get("shallow") == Some(&Json::Bool(true)) {
        locked.remove("revCount");
    }
    Ok((locked, scratch))
}

/// Locks a directory, or the files that are checked out.
pub(crate) fn local(attrs: &Attrs, dir: &Path) -> Result<(Attrs, PathBuf), BuildError> {
    let text = |key: &str| attrs.get(key).and_then(Json::as_str).unwrap_or_default();
    if text("type") == "path" {
        return directory_as_is(Path::new(text("path")));
    }
    let repo = Path::new(text("url").trim_start_matches("file://"));
    let (locked, scratch) = checked_out(repo, attrs, dir)?;
    add(locked, None, &scratch.0.join("source"), dir)
}

fn finish(
    path: PathBuf,
    locked: Attrs,
    dir: &str,
    here: PathBuf,
    copy: Option<Scratch>,
) -> Result<Flake, BuildError> {
    let store_path = flake_lock::store_path(&locked).expect("it has a NAR hash").to_string();
    if !path.join(dir).join("flake.nix").exists() {
        let why = if copy.is_some() { "; Git doesn't have it yet, so `git add` it" } else { "" };
        return Err(BuildError::Usage(format!("no flake.nix in {store_path}/{dir}{why}")));
    }
    Ok(Flake { path, store_path, locked, dir: dir.to_owned(), here: Some(here), _copy: copy })
}

/// A directory with all that is in it, which isn't copied.
fn from_directory(path: &Path, dir: &str) -> Result<Flake, BuildError> {
    let (locked, path) = directory_as_is(path)?;
    let here = path.join(dir);
    finish(path, locked, dir, here, None)
}

fn directory_as_is(path: &Path) -> Result<(Attrs, PathBuf), BuildError> {
    fn newest(path: &Path) -> io::Result<i64> {
        let meta = fs::symlink_metadata(path)?;
        let mut time = std::os::unix::fs::MetadataExt::mtime(&meta);
        if meta.is_dir() {
            for entry in fs::read_dir(path)? {
                time = time.max(newest(&entry?.path())?);
            }
        }
        Ok(time)
    }
    let path = fs::canonicalize(path).map_err(|e| BuildError::Usage(format!("{}: {e}", path.display())))?;
    let locked = Attrs::from([
        ("type".to_owned(), Json::String("path".into())),
        ("path".to_owned(), Json::String(path.to_string_lossy().into_owned())),
        ("lastModified".to_owned(), Json::Number(newest(&path)?.max(0).to_string())),
        ("narHash".to_owned(), Json::String(format!("sha256-{}", base64::encode(&nar::hash_path(&path)?.0)))),
    ]);
    Ok((locked, path))
}

/// The files that Git knows of: those of the last commit, or if any of them
/// was changed since, as they are now.
fn from_repository(repo: &Path, attrs: &Attrs, dir: &str, sources: &Path) -> Result<Flake, BuildError> {
    let (mut locked, scratch) = checked_out(repo, attrs, sources)?;
    let hash = base64::encode(&nar::hash_path(&scratch.0.join("source"))?.0);
    locked.insert("narHash".into(), Json::String(format!("sha256-{hash}")));
    finish(scratch.0.join("source"), locked, dir, repo.join(dir), Some(scratch))
}
