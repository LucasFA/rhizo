//! Removing what rhizo keeps in `~/.cache/rhizo` and hasn't used for some
//! time. All of it can be downloaded, built or evaluated again.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rhizo_core::store_root::StoreRoot;
use rhizo_core::{StorePath, nar};

use crate::profile::Profile;
use crate::{BuildError, cache_dir};

/// What is kept, and in which directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Sources of flakes and the like, and what references to them meant.
    Source,
    /// Indexes of flakes.
    Index,
    /// What evaluations needed to have built.
    Build,
    /// What was installed once, and the generations with it.
    Profile,
}

impl Kind {
    pub const ALL: [Kind; 4] = [Kind::Source, Kind::Index, Kind::Build, Kind::Profile];

    pub fn name(self) -> &'static str {
        match self {
            Kind::Source => "source",
            Kind::Index => "index",
            Kind::Build => "build",
            Kind::Profile => "profile",
        }
    }
}

#[derive(Debug)]
pub struct Item {
    pub kind: Kind,
    pub path: PathBuf,
    /// What it takes on the disk.
    pub bytes: u64,
    /// In seconds since 1970.
    pub last_used: u64,
}

#[derive(Debug, Default)]
pub struct Cleaned {
    pub removed: Vec<Item>,
    pub kept: Vec<Item>,
}

/// Notes that something is still of use.
pub(crate) fn mark_used(path: &Path) {
    // Without that, it is only removed too early.
    let _ = fs::File::open(path).and_then(|file| file.set_modified(SystemTime::now()));
}

/// Removes what was last used longer ago than `age`, or with `dry_run` only
/// finds it.
pub fn clean(profile: &Profile, age: Duration, dry_run: bool) -> Result<Cleaned, BuildError> {
    let mut cleaned = clean_in(&cache_dir("")?, age, dry_run)?;
    clean_profile(profile, age, dry_run, &mut cleaned)?;
    Ok(cleaned)
}

/// Removes the generations of `profile` that aren't the current one, and the
/// paths that only they need.
pub fn clean_profile(
    profile: &Profile,
    age: Duration,
    dry_run: bool,
    cleaned: &mut Cleaned,
) -> Result<(), BuildError> {
    let since = SystemTime::now().checked_sub(age).unwrap_or(UNIX_EPOCH);
    let current = profile.current()?.map(|g| g.number);
    let mut keep = BTreeSet::new();
    for generation in profile.generations()? {
        let dir = profile.directory(generation.number);
        let used = fs::metadata(profile.manifest(generation.number))?.modified()?;
        let item = item(Kind::Profile, dir, used)?;
        if used >= since || current == Some(generation.number) {
            keep.extend(generation.packages.into_iter().flat_map(|p| p.paths));
            cleaned.kept.push(item);
            continue;
        }
        if !dry_run {
            nar::remove_tree(&item.path)?;
        }
        cleaned.removed.push(item);
    }
    let mut files = Vec::new();
    clean_store(
        &StoreRoot::new(profile.store_dir()),
        Kind::Profile,
        since,
        &keep,
        dry_run,
        cleaned,
        &mut files,
    )?;
    clean_files(files, since, dry_run, cleaned)
}

pub fn clean_in(dir: &Path, age: Duration, dry_run: bool) -> Result<Cleaned, BuildError> {
    let since = SystemTime::now().checked_sub(age).unwrap_or(UNIX_EPOCH);
    let mut cleaned = Cleaned::default();
    let mut files = Vec::new();
    for (kind, name) in [(Kind::Source, "sources"), (Kind::Index, "index")] {
        files.extend(entries(&dir.join(name))?.into_iter().map(|path| (kind, path)));
    }

    let store = StoreRoot::new(dir.join("store"));
    clean_store(&store, Kind::Build, since, &BTreeSet::new(), dry_run, &mut cleaned, &mut files)?;
    clean_files(files, since, dry_run, &mut cleaned)?;
    Ok(cleaned)
}

/// Removes paths from a store root, and adds the files that belong to none to
/// `files`.
fn clean_store(
    store: &StoreRoot,
    kind: Kind,
    since: SystemTime,
    keep: &BTreeSet<StorePath>,
    dry_run: bool,
    cleaned: &mut Cleaned,
    files: &mut Vec<(Kind, PathBuf)>,
) -> Result<(), BuildError> {
    let unused = store.unused_since(since, keep)?;
    for (path, used) in store.valid()? {
        if unused.iter().all(|(p, _)| *p != path) {
            cleaned.kept.push(item(kind, store.real_path(&path), used)?);
        }
    }
    for (path, used) in unused {
        cleaned.removed.push(item(kind, store.real_path(&path), used)?);
        if !dry_run {
            store.remove(&path)?;
        }
    }
    // Logs, and what was interrupted.
    for part in [store.store_dir(), store.var_dir().join("builds"), store.var_dir().join("logs")] {
        let is_valid = |path: &PathBuf| {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            StorePath::from_base_name(&name).is_ok_and(|p| store.is_valid(&p))
        };
        files.extend(entries(&part)?.into_iter().filter(|p| !is_valid(p)).map(|p| (kind, p)));
    }
    Ok(())
}

fn clean_files(
    files: Vec<(Kind, PathBuf)>,
    since: SystemTime,
    dry_run: bool,
    cleaned: &mut Cleaned,
) -> Result<(), BuildError> {
    for (kind, path) in files {
        // Not when its contents changed: in a store, all files are from 1970,
        // also those that another process has just put there.
        let meta = fs::symlink_metadata(&path)?;
        let used = UNIX_EPOCH + Duration::new(meta.ctime() as u64, meta.ctime_nsec() as u32);
        let item = item(kind, path, used)?;
        if used >= since {
            cleaned.kept.push(item);
            continue;
        }
        if !dry_run {
            nar::remove_tree(&item.path)?;
        }
        cleaned.removed.push(item);
    }
    Ok(())
}

fn item(kind: Kind, path: PathBuf, used: SystemTime) -> io::Result<Item> {
    fn size(path: &Path) -> io::Result<u64> {
        let meta = fs::symlink_metadata(path)?;
        let mut bytes = meta.blocks() * 512;
        if meta.is_dir() {
            for entry in fs::read_dir(path)? {
                bytes += size(&entry?.path())?;
            }
        }
        Ok(bytes)
    }
    let last_used = used.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    Ok(Item { kind, bytes: size(&path)?, path, last_used })
}

fn entries(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut paths = match fs::read_dir(dir) {
        Ok(entries) => entries.map(|entry| Ok(entry?.path())).collect::<io::Result<Vec<_>>>()?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e),
    };
    paths.sort();
    Ok(paths)
}
