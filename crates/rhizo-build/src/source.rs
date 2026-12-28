//! Getting the source that a locked flake reference means: from GitHub and
//! the like, a tarball, a Git repository or a directory.
//!
//! What it gets has to have the NAR hash of the lock, so nothing that comes
//! from the network is trusted. Sources are kept, by their store path, in
//! `~/.cache/rhizo/sources`.

use std::collections::BTreeSet;
use std::fs;
use std::io::{self, Read, Write as _};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

use rhizo_cache::{Body, CacheError, Client, decompress, tar};
use rhizo_core::flake_ref::{self, Attrs};
use rhizo_core::json::Json;
use rhizo_core::{base64, flake_lock, nar};

use crate::BuildError;
use crate::resolve::{self, Registries};

/// Where sources are kept: `~/.cache/rhizo/sources`.
pub fn directory() -> Result<PathBuf, BuildError> {
    crate::cache_dir("sources")
}

/// A place in `dir` for something unfinished, removed when dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn new(dir: &Path) -> io::Result<Scratch> {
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
        let (time, count) = git_history(url, text("ref"), rev, shallow, &scratch.0)?;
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
    let url = match need("type")? {
        "github" => match text("host") {
            None | Some("github.com") => {
                format!(
                    "https://github.com/{}/{}/archive/{}.tar.gz",
                    path("owner")?,
                    path("repo")?,
                    path("rev")?
                )
            }
            Some(host) => format!(
                "https://{host}/api/v3/repos/{}/{}/tarball/{}",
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
            git_tree(need("url")?, text("ref"), need("rev")?, scratch, tree, is_set(locked, "exportIgnore"))?;
            return Ok(None);
        }
        kind => return Err(BuildError::Unsupported(format!("flake inputs of type {kind:?}"))),
    };
    let missing = || CacheError::Http { url: url.clone(), reason: "not found".into() };
    let mut body = Client::default().get(&url)?.ok_or_else(missing)?;
    if text("type") == Some("file") {
        io::copy(&mut body, &mut fs::File::create_new(tree)?)?;
        return Ok(None);
    }
    unpack(body, scratch, tree).map(Some).map_err(|e| failed(format!("cannot unpack it: {e}")))
}

/// Unpacks a tar file with any compression. If all of it is in a single
/// directory, that is the source.
fn unpack(mut from: Body, scratch: &Path, tree: &Path) -> Result<u64, BuildError> {
    let mut start = Vec::new();
    (&mut from).take(6).read_to_end(&mut start)?;
    let compression = match &start[..] {
        [0x1f, 0x8b, ..] => "gzip",
        [0x28, 0xb5, 0x2f, 0xfd, ..] => "zstd",
        [0xfd, b'7', b'z', b'X', b'Z', 0] => "xz",
        [b'B', b'Z', b'h', ..] => return Err(BuildError::Unsupported("bzip2".into())),
        [b'P', b'K', 3, 4, ..] => return Err(BuildError::Unsupported("zip files".into())),
        _ => "none",
    };
    let all = scratch.join("all");
    fs::create_dir(&all)?;
    let time = tar::unpack(decompress(compression, Box::new(io::Cursor::new(start).chain(from)))?, &all)?;
    let mut entries = fs::read_dir(&all)?;
    let single = match (entries.next().transpose()?, entries.next()) {
        (Some(only), None) if only.file_type()?.is_dir() => only.path(),
        _ => all,
    };
    fs::rename(single, tree)?;
    Ok(time)
}

/// Runs Git without its configuration, and gives what it prints.
pub(crate) fn git(args: &[&str], dir: &Path) -> Result<Vec<u8>, BuildError> {
    let out = git_command(dir)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| BuildError::Host(format!("cannot run git: {e}")))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(BuildError::Host(format!("git {}: {}", args.join(" "), err.trim())));
    }
    Ok(out.stdout)
}

fn git_command(dir: &Path) -> Command {
    let mut git = Command::new("git");
    git.arg("-C").arg(dir).env("GIT_TERMINAL_PROMPT", "0");
    // Set when a hook runs this, for another repository.
    for name in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_PREFIX"] {
        git.env_remove(name);
    }
    git
}

/// The files of a commit as they are in the repository: `git archive` and
/// `git checkout` may change them, as `.gitattributes` says.
fn git_tree(
    url: &str,
    name: Option<&str>,
    rev: &str,
    scratch: &Path,
    tree: &Path,
    export: bool,
) -> Result<(), BuildError> {
    if url.starts_with('-') || !rev.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(BuildError::Usage(format!("not a Git source: {url} at {rev}")));
    }
    let repo = scratch.join("git");
    fs::create_dir(&repo)?;
    git(&["init", "--quiet", "--bare"], &repo)?;
    // Not every server gives a commit by its hash.
    let shallow = git(&["fetch", "--quiet", "--depth=1", "--end-of-options", url, rev], &repo);
    if let Err(e) = shallow {
        let name = name.unwrap_or("HEAD");
        git(&["fetch", "--quiet", "--end-of-options", url, name], &repo).map_err(|_| e)?;
    }
    write_tree(&repo, rev, tree, export)
}

/// The time of a commit, and the number of commits up to it unless `shallow`.
fn git_history(
    url: &str,
    name: Option<&str>,
    rev: &str,
    shallow: bool,
    scratch: &Path,
) -> Result<(String, Option<String>), BuildError> {
    let repo = scratch.join("git");
    if !shallow {
        // Only commits, without files, from servers that can do that.
        git(&["remote", "add", "origin", url], &repo)?;
        let all = ["fetch", "--quiet", "--filter=tree:0", "--no-tags"];
        let whole = if repo.join("shallow").exists() { &["--unshallow"][..] } else { &[] };
        let fetch = |what: &str| git(&[&all[..], whole, &["origin", what]].concat(), &repo);
        fetch(rev).or_else(|_| fetch(name.unwrap_or("HEAD")))?;
    }
    let ask = |args: &[&str]| git(args, &repo).map(|out| String::from_utf8_lossy(&out).trim().to_owned());
    let count = if shallow { None } else { Some(ask(&["rev-list", "--count", rev])?) };
    Ok((ask(&["log", "-1", "--format=%ct", rev])?, count))
}

/// With `export`, without the files that `.gitattributes` leaves out of an
/// export.
fn write_tree(repo: &Path, rev: &str, tree: &Path, export: bool) -> Result<(), BuildError> {
    use std::os::unix::ffi::OsStrExt;
    let odd =
        |what: &[u8]| BuildError::Host(format!("unexpected from git: {}", String::from_utf8_lossy(what)));
    let listed = git(&["ls-tree", "-rz", rev], repo)?;
    let mut files = Vec::new();
    for line in listed.split(|b| *b == 0).filter(|line| !line.is_empty()) {
        let tab = line.iter().position(|b| *b == b'\t').ok_or_else(|| odd(line))?;
        let about = String::from_utf8_lossy(&line[..tab]);
        let mut about = about.split(' ');
        let (Some(mode), Some(_), Some(object)) = (about.next(), about.next(), about.next()) else {
            return Err(odd(line));
        };
        files.push((mode.to_owned(), object.to_owned(), line[tab + 1..].to_vec()));
    }
    if export {
        let index = tree.with_extension("index");
        let read = git_command(repo).env("GIT_INDEX_FILE", &index).args(["read-tree", rev]).status();
        if !read.is_ok_and(|status| status.success()) {
            return Err(BuildError::Host(format!("git cannot read the files of {rev}")));
        }
        let left_out = left_out(repo, Some(&index), files.iter().map(|f| &*f.2))?;
        files.retain(|f| !is_in(&f.2, &left_out));
    }
    let mut cat = git_command(repo)
        .args(["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| BuildError::Host(format!("cannot run git: {e}")))?;
    let mut ask = cat.stdin.take().expect("piped");
    let mut answers = io::BufReader::new(cat.stdout.take().expect("piped"));
    fs::create_dir_all(tree)?;
    for (mode, object, name) in &files {
        // A repository can hold any name, also `..`.
        let path = &tar::inside(tree, name)?;
        if mode == "160000" {
            // A submodule, which Nix leaves as an empty directory.
            fs::create_dir_all(path)?;
            continue;
        }
        writeln!(ask, "{object}")?;
        ask.flush()?;
        let mut header = String::new();
        io::BufRead::read_line(&mut answers, &mut header)?;
        let size = header.trim_end().rsplit(' ').next().and_then(|n| n.parse().ok());
        let mut data = (&mut answers).take(size.ok_or_else(|| odd(header.as_bytes()))?);
        if mode == "120000" {
            let mut target = Vec::new();
            data.read_to_end(&mut target)?;
            symlink(std::ffi::OsStr::from_bytes(&target), path)?;
        } else {
            let mut file = fs::File::create_new(path)?;
            io::copy(&mut data, &mut file)?;
            if mode == "100755" {
                file.set_permissions(fs::Permissions::from_mode(0o755))?;
            }
        }
        answers.read_exact(&mut [0])?;
    }
    drop(ask);
    cat.wait()?;
    Ok(())
}

/// The files and directories that have the attribute `export-ignore`, as the
/// files in `index` say, or those that are checked out.
fn left_out<'a>(
    repo: &Path,
    index: Option<&Path>,
    files: impl Iterator<Item = &'a [u8]>,
) -> Result<BTreeSet<Vec<u8>>, BuildError> {
    let mut ask = BTreeSet::new();
    let mut has_any = false;
    for name in files {
        has_any |= name.rsplit(|b| *b == b'/').next() == Some(b".gitattributes");
        ask.extend(parents(name));
    }
    if !has_any {
        return Ok(BTreeSet::new());
    }
    let mut git = git_command(repo);
    git.args(["check-attr", "-z", "--stdin"]);
    if let Some(index) = index {
        git.env("GIT_INDEX_FILE", index).arg("--cached");
    }
    let failed = |e: io::Error| BuildError::Host(format!("cannot run git: {e}"));
    let git = git.arg("export-ignore").stdin(Stdio::piped()).stdout(Stdio::piped()).spawn();
    let mut git = git.map_err(failed)?;
    let mut stdin = git.stdin.take().expect("piped");
    let ask = ask.into_iter().flat_map(|name| [name, b"\0"]).collect::<Vec<_>>().concat();
    // It answers before it has read everything.
    let out = std::thread::scope(|s| {
        s.spawn(move || stdin.write_all(&ask));
        git.wait_with_output()
    });
    let out = out.map_err(failed)?;
    if !out.status.success() {
        return Err(BuildError::Host("git check-attr failed".into()));
    }
    let answers: Vec<_> = out.stdout.split(|b| *b == 0).collect();
    Ok(answers.chunks_exact(3).filter(|a| a[2] == b"set").map(|a| a[0].to_vec()).collect())
}

/// `a`, `a/b` and `a/b/c` for `a/b/c`.
fn parents(name: &[u8]) -> impl Iterator<Item = &[u8]> {
    let ends = name.iter().enumerate().filter(|(_, b)| **b == b'/').map(|(i, _)| i);
    ends.chain([name.len()]).map(|end| &name[..end])
}

fn is_in(name: &[u8], set: &BTreeSet<Vec<u8>>) -> bool {
    !set.is_empty() && parents(name).any(|parent| set.contains(parent))
}

/// Refuses a Git reference that asks for more than this can do. Above all, a
/// signature that isn't checked must not look as if it was.
fn supported(attrs: &Attrs) -> Result<(), BuildError> {
    match ["submodules", "lfs", "verifyCommit"].iter().find(|key| is_set(attrs, key)) {
        Some(key) => {
            let what = flake_ref::to_url(attrs).unwrap_or_else(|| Json::Object(attrs.clone()).dump());
            Err(BuildError::Unsupported(format!("'{key}', for {what}")))
        }
        None => Ok(()),
    }
}

fn is_set(attrs: &Attrs, key: &str) -> bool {
    attrs.get(key) == Some(&Json::Bool(true))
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

/// Finds the flake that a reference (without fragment) means.
pub fn find(flake_ref: &str, sources: &Path) -> Result<Flake, BuildError> {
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
                (dir, "") | ("", dir) => from_repository(repo, dir, sources),
                _ => Err(BuildError::Usage(format!("{flake_ref}: 'dir' has no meaning there"))),
            }
        }
        Some("git")
            if flake_ref.starts_with("git+file://")
                && !["ref", "rev"].iter().any(|k| attrs.contains_key(*k)) =>
        {
            let url = text("url").unwrap_or_default();
            from_repository(Path::new(url.trim_start_matches("file://")), dir, sources)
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

/// Locks a directory, or the files that are checked out.
pub(crate) fn local(attrs: &Attrs, dir: &Path) -> Result<(Attrs, PathBuf), BuildError> {
    let text = |key: &str| attrs.get(key).and_then(Json::as_str).unwrap_or_default();
    if text("type") == "path" {
        return directory_as_is(Path::new(text("path")));
    }
    supported(attrs)?;
    let repo = Path::new(text("url").trim_start_matches("file://"));
    let (mut locked, scratch) = checked_out(repo, dir, is_set(attrs, "exportIgnore"))?;
    // What it says about how to get it.
    for (key, value) in attrs {
        locked.entry(key.clone()).or_insert_with(|| value.clone());
    }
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
fn from_repository(repo: &Path, dir: &str, sources: &Path) -> Result<Flake, BuildError> {
    let (mut locked, scratch) = checked_out(repo, sources, false)?;
    let hash = base64::encode(&nar::hash_path(&scratch.0.join("source"))?.0);
    locked.insert("narHash".into(), Json::String(format!("sha256-{hash}")));
    finish(scratch.0.join("source"), locked, dir, repo.join(dir), Some(scratch))
}

/// Copies those files to `source` in the directory that it gives.
fn checked_out(repo: &Path, sources: &Path, export: bool) -> Result<(Attrs, Scratch), BuildError> {
    let ask = |args: &[&str]| git(args, repo).map(|out| String::from_utf8_lossy(&out).trim().to_owned());
    let mut locked = Attrs::from([
        ("type".to_owned(), Json::String("git".into())),
        ("url".to_owned(), Json::String(format!("file://{}", repo.display()))),
    ]);
    let head = ask(&["rev-parse", "--verify", "--quiet", "HEAD^{commit}"]).ok();
    let is_dirty = !ask(&["status", "--porcelain", "--untracked-files=no"])?.is_empty();
    let time = head.as_ref().map(|rev| ask(&["log", "-1", "--format=%ct", rev])).transpose()?;
    locked.insert("lastModified".into(), Json::Number(time.unwrap_or("0".into())));
    let scratch = Scratch::new(sources)?;
    let tree = scratch.0.join("source");
    match head {
        Some(rev) if !is_dirty => {
            if ask(&["rev-parse", "--is-shallow-repository"])? != "true" {
                let count = ask(&["rev-list", "--count", &rev])?;
                locked.insert("revCount".into(), Json::Number(count));
            }
            write_tree(repo, &rev, &tree, export)?;
            let branch = ask(&["symbolic-ref", "--quiet", "HEAD"]);
            if let Ok(branch) = branch {
                locked.insert("ref".into(), Json::String(branch));
            }
            locked.insert("rev".into(), Json::String(rev));
        }
        head => {
            if let Some(rev) = head {
                locked.insert("dirtyRev".into(), Json::String(format!("{rev}-dirty")));
                locked.insert("dirtyShortRev".into(), Json::String(format!("{}-dirty", &rev[..7])));
            }
            copy_known(repo, &tree, export)?;
        }
    }
    Ok((locked, scratch))
}

/// Copies the files that are in Git's index, as they are now.
fn copy_known(repo: &Path, tree: &Path, export: bool) -> Result<(), BuildError> {
    use std::os::unix::ffi::OsStrExt;
    fs::create_dir_all(tree)?;
    let listed = git(&["ls-files", "-z"], repo)?;
    let mut names: BTreeSet<_> = listed.split(|b| *b == 0).filter(|n| !n.is_empty()).collect();
    if export {
        let left_out = left_out(repo, None, names.iter().copied())?;
        names.retain(|name| !is_in(name, &left_out));
    }
    for name in names {
        let from = repo.join(std::ffi::OsStr::from_bytes(name));
        // It may be deleted, but not yet from the index.
        let Ok(meta) = fs::symlink_metadata(&from) else { continue };
        let to = tar::inside(tree, name)?;
        if meta.is_symlink() {
            symlink(fs::read_link(&from)?, to)?;
        } else if meta.is_dir() {
            // A submodule.
            fs::create_dir_all(to)?;
        } else {
            fs::copy(&from, &to)?;
        }
    }
    Ok(())
}
