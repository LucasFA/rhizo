//! Getting the source that a locked flake reference means: from GitHub and
//! the like, a tarball, a Git repository or a directory.
//!
//! What it gets has to have the NAR hash of the lock, so nothing that comes
//! from the network is trusted. Sources are kept, by their store path, in
//! `~/.cache/rhizo/sources`.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read, Write as _};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

use rhizo_cache::{CacheError, Client, decompress, tar};
use rhizo_core::json::Json;
use rhizo_core::{base64, flake_lock, nar};

use crate::BuildError;

/// The attributes of a flake reference, as in a lock file.
pub type Attrs = BTreeMap<String, Json>;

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
    let name = || flake_lock::to_url(locked).unwrap_or_else(|| Json::Object(locked.clone()).dump());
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
    let path = |key: &str| need(key).map(|s| flake_lock::encode(s, ""));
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
            flake_lock::encode(need("owner")?, "~"),
            path("repo")?,
            path("rev")?
        ),
        "tarball" | "file" => need("url")?.to_owned(),
        "git" => {
            if locked.get("submodules") == Some(&Json::Bool(true))
                || locked.get("lfs") == Some(&Json::Bool(true))
            {
                return Err(BuildError::Unsupported(format!("submodules and LFS, for {}", name())));
            }
            git_tree(need("url")?, text("ref"), need("rev")?, &scratch.0, &tree)?;
            String::new()
        }
        kind => return Err(BuildError::Unsupported(format!("flake inputs of type {kind:?}"))),
    };
    if !url.is_empty() {
        let missing = || CacheError::Http { url: url.clone(), reason: "not found".into() };
        let body = Client::default().get(&url)?.ok_or_else(missing)?;
        if text("type") == Some("file") {
            let mut body = body;
            io::copy(&mut body, &mut fs::File::create_new(&tree)?)?;
        } else {
            unpack(body, &scratch.0, &tree).map_err(|e| failed(format!("cannot unpack it: {e}")))?;
        }
    }
    check(&tree)?;
    // Another process may have been faster.
    match fs::rename(&tree, &kept) {
        Err(e) if fs::symlink_metadata(&kept).is_err() => Err(e.into()),
        _ => Ok(kept),
    }
}

/// Unpacks a tar file with any compression. If all of it is in a single
/// directory, that is the source.
fn unpack(mut from: Box<dyn Read + Send>, scratch: &Path, tree: &Path) -> Result<(), BuildError> {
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
    tar::unpack(decompress(compression, Box::new(io::Cursor::new(start).chain(from)))?, &all)?;
    let mut entries = fs::read_dir(&all)?;
    let single = match (entries.next().transpose()?, entries.next()) {
        (Some(only), None) if only.file_type()?.is_dir() => only.path(),
        _ => all,
    };
    Ok(fs::rename(single, tree)?)
}

/// Runs Git without its configuration, and gives what it prints.
fn git(args: &[&str], dir: &Path) -> Result<Vec<u8>, BuildError> {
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
    git
}

/// The files of a commit as they are in the repository: `git archive` and
/// `git checkout` may change them, as `.gitattributes` says.
fn git_tree(url: &str, name: Option<&str>, rev: &str, scratch: &Path, tree: &Path) -> Result<(), BuildError> {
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
    write_tree(&repo, rev, tree)
}

fn write_tree(repo: &Path, rev: &str, tree: &Path) -> Result<(), BuildError> {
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
