//! Sources from Git, by running `git`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::process::{Command, Stdio};

use rhizo_cache::tar;
use rhizo_core::flake_ref::Attrs;
use rhizo_core::json::Json;

use crate::BuildError;
use crate::source::Scratch;

/// Runs Git without its configuration, and gives what it prints.
pub fn git(args: &[&str], dir: &Path) -> Result<Vec<u8>, BuildError> {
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

/// Where a commit is.
pub struct Commit<'a> {
    pub url: &'a str,
    /// A branch, or the like, that has it.
    pub name: Option<&'a str>,
    pub rev: &'a str,
}

/// Which files of a commit are wanted.
#[derive(Clone, Copy)]
pub struct With {
    /// Not those that `.gitattributes` leaves out of an export.
    pub export: bool,
    pub submodules: bool,
}

impl With {
    pub fn of(attrs: &Attrs) -> With {
        let is_set = |key: &str| attrs.get(key) == Some(&Json::Bool(true));
        With { export: is_set("exportIgnore"), submodules: is_set("submodules") }
    }
}

/// The files of a commit as they are in the repository: `git archive` and
/// `git checkout` may change them, as `.gitattributes` says.
pub fn fetch(from: &Commit, scratch: &Path, tree: &Path, with: With) -> Result<(), BuildError> {
    let Commit { url, name, rev } = *from;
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
    write_tree(&repo, rev, tree, with.export)?;
    if with.submodules { submodules(&repo, from, scratch, tree, with) } else { Ok(()) }
}

/// Fetches the submodules of a commit, and theirs, into `tree`.
fn submodules(repo: &Path, of: &Commit, scratch: &Path, tree: &Path, with: With) -> Result<(), BuildError> {
    let listed = git(&["ls-tree", "-rz", of.rev], repo)?;
    let links = links(&listed);
    let is_local = |url: &str| url.starts_with('/') || url.starts_with("file:");
    for (i, (path, module)) in configured(&tree.join(".gitmodules"))?.into_iter().enumerate() {
        let Some(rev) = links.get(path.as_bytes()) else { continue };
        let place = tar::inside(tree, path.as_bytes())?;
        // One that isn't exported has no directory.
        if !place.is_dir() {
            continue;
        }
        let url = resolve_url(&module.url, &base(of.url));
        // What is on this computer isn't for others to look at.
        if is_local(&url) && !is_local(of.url) {
            return Err(BuildError::Host(format!("{}: its submodule {path} is at {url}", of.url)));
        }
        let scratch = scratch.join(format!("submodule-{i}"));
        fs::create_dir(&scratch)?;
        let name = match &*module.branch {
            "." => of.name,
            _ => Some("refs/*:refs/*"),
        };
        let source = scratch.join("source");
        fetch(&Commit { url: &url, name, rev }, &scratch, &source, with)?;
        fs::remove_dir(&place)?;
        fs::rename(&source, &place)?;
    }
    Ok(())
}

/// The commits of submodules in what `ls-tree` lists, or `ls-files --stage`.
fn links<'l>(listed: &'l [u8]) -> BTreeMap<&'l [u8], &'l str> {
    let link = |line: &'l [u8]| {
        let tab = line.iter().position(|b| *b == b'\t')?;
        let about = std::str::from_utf8(&line[..tab]).ok()?;
        let rev = about.strip_prefix("160000 ")?.split(' ').find(|word| word.len() >= 40)?;
        Some((&line[tab + 1..], rev))
    };
    listed.split(|b| *b == 0).filter_map(link).collect()
}

#[derive(Default)]
struct Submodule {
    url: String,
    branch: String,
}

/// What a file `.gitmodules` says, by the path of the submodule.
fn configured(file: &Path) -> Result<BTreeMap<String, Submodule>, BuildError> {
    // Git doesn't follow a link either.
    if !fs::symlink_metadata(file).is_ok_and(|m| m.is_file()) {
        return Ok(BTreeMap::new());
    }
    let dir = file.parent().expect("a file in a directory");
    let args = ["config", "--no-includes", "-z", "--file", ".gitmodules", "--list"];
    let listed = String::from_utf8_lossy(&git(&args, dir)?).into_owned();
    let mut modules: BTreeMap<&str, (String, Submodule)> = BTreeMap::new();
    for entry in listed.split('\0') {
        let (key, value) = entry.split_once('\n').unwrap_or((entry, ""));
        let Some((name, key)) = key.strip_prefix("submodule.").and_then(|key| key.rsplit_once('.')) else {
            continue;
        };
        let (path, module) = modules.entry(name).or_default();
        match key {
            "path" => *path = value.trim_matches('/').to_owned(),
            "url" => module.url = value.to_owned(),
            "branch" => module.branch = value.to_owned(),
            _ => {}
        }
    }
    Ok(modules.into_values().filter(|(path, _)| !path.is_empty()).collect())
}

/// What relative addresses in a repository start from: where it comes from
/// itself, if it is a clone on this computer.
fn base(url: &str) -> String {
    let path = Path::new(url.strip_prefix("file://").unwrap_or(url));
    let origin = (path.is_absolute() && path.join(".git").exists())
        .then(|| git(&["config", "--get", "remote.origin.url"], path).ok())
        .flatten();
    origin.map_or(url.to_owned(), |origin| String::from_utf8_lossy(&origin).trim().to_owned())
}

/// The address of a submodule, which can be relative to that of the
/// repository.
fn resolve_url(url: &str, base: &str) -> String {
    if !url.starts_with("./") && !url.starts_with("../") {
        return url.to_owned();
    }
    let (mut base, mut rest) = (base.trim_end_matches('/'), url);
    loop {
        if let Some(up) = rest.strip_prefix("../") {
            // In `host:a`, there is no slash to stop at.
            let end = base.rfind('/').or_else(|| base.rfind(':').map(|i| i + 1));
            (base, rest) = (&base[..end.unwrap_or(0)], up);
        } else if let Some(here) = rest.strip_prefix("./") {
            rest = here;
        } else {
            let slash = if base.ends_with(':') { "" } else { "/" };
            return format!("{base}{slash}{}", rest.trim_end_matches('/'));
        }
    }
}

/// The time of a commit, and the number of commits up to it unless `shallow`.
pub fn history(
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

/// Copies those files to `source` in the directory that it gives.
pub fn checked_out(repo: &Path, sources: &Path, with: With) -> Result<(Attrs, Scratch), BuildError> {
    let ask = |args: &[&str]| git(args, repo).map(|out| String::from_utf8_lossy(&out).trim().to_owned());
    let mut locked = Attrs::from([
        ("type".to_owned(), Json::String("git".into())),
        ("url".to_owned(), Json::String(format!("file://{}", repo.display()))),
    ]);
    let head = ask(&["rev-parse", "--verify", "--quiet", "HEAD^{commit}"]).ok();
    let status = ["status", "--porcelain", "--untracked-files=no", "--ignore-submodules=all"];
    let mut is_dirty = !ask(&status)?.is_empty();
    let time = head.as_ref().map(|rev| ask(&["log", "-1", "--format=%ct", rev])).transpose()?;
    locked.insert("lastModified".into(), Json::Number(time.unwrap_or("0".into())));
    let scratch = Scratch::new(sources)?;
    let tree = scratch.0.join("source");
    // Submodules are as they are now, on whatever commit.
    let mut modules = Vec::new();
    if with.submodules {
        let listed = git(&["ls-files", "-z", "--stage"], repo)?;
        let configured = configured(&repo.join(".gitmodules"))?;
        for path in links(&listed).keys() {
            let path = String::from_utf8_lossy(path).into_owned();
            if configured.get(&path).is_none_or(|module| module.url.is_empty()) {
                continue;
            }
            let module = repo.join(&path);
            if !module.join(".git").exists() {
                let how = "`git submodule update --init` does that";
                let message = format!("the submodule {path} of {} isn't checked out; {how}", repo.display());
                return Err(BuildError::Usage(message));
            }
            let (about, files) = checked_out(&module, sources, with)?;
            is_dirty |= !about.contains_key("rev");
            modules.push((path, files));
        }
    }
    match head {
        Some(rev) if !is_dirty => {
            if ask(&["rev-parse", "--is-shallow-repository"])? != "true" {
                let count = ask(&["rev-list", "--count", &rev])?;
                locked.insert("revCount".into(), Json::Number(count));
            }
            write_tree(repo, &rev, &tree, with.export)?;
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
            copy_known(repo, &tree, with.export)?;
        }
    }
    for (path, files) in modules {
        let place = tar::inside(&tree, path.as_bytes())?;
        if place.is_dir() {
            fs::remove_dir(&place)?;
            fs::rename(files.0.join("source"), &place)?;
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

#[cfg(test)]
mod tests {
    use super::resolve_url;

    #[test]
    fn relative_urls() {
        for (url, base, resolved) in [
            ("https://a.org/b", "https://example.org/x/y", "https://a.org/b"),
            ("../b", "https://example.org/x/y", "https://example.org/x/b"),
            ("../../b/c.git", "https://example.org/x/y/", "https://example.org/b/c.git"),
            ("./b", "file:///x/y", "file:///x/y/b"),
            ("../b", "git@example.org:x/y", "git@example.org:x/b"),
            ("../../a/b", "git@example.org:x/y", "git@example.org:a/b"),
        ] {
            assert_eq!(resolve_url(url, base), resolved, "{url} from {base}");
        }
    }
}
