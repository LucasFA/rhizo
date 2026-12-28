//! Store roots: a directory holding `nix/store/…`, with rhizo's record of
//! which paths in it are valid.
//!
//! Paths keep their `/nix/store` names, so their hashes don't change, but
//! live under the root on disk (like Nix's chroot stores). A path is *valid*
//! once its record exists in `nix/var/rhizo/valid/<base name>.narinfo`.
//! Records are written last, and only after the path's references are valid,
//! so the valid set is always closed under references.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::StorePath;
use crate::nar;
use crate::narinfo::NarInfo;

pub struct StoreRoot {
    root: PathBuf,
}

impl StoreRoot {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The directory that plays `/nix/store`.
    pub fn store_dir(&self) -> PathBuf {
        self.root.join("nix/store")
    }

    /// rhizo's own state: validity records, build directories, logs.
    pub fn var_dir(&self) -> PathBuf {
        self.root.join("nix/var/rhizo")
    }

    /// Where `path` lives on disk.
    pub fn real_path(&self, path: &StorePath) -> PathBuf {
        self.root.join(path.to_string().trim_start_matches('/'))
    }

    fn record_path(&self, path: &StorePath) -> PathBuf {
        self.var_dir().join("valid").join(format!("{}.narinfo", path.base_name()))
    }

    /// Creates the store and state directories.
    pub fn prepare(&self) -> io::Result<()> {
        fs::create_dir_all(self.store_dir())?;
        fs::create_dir_all(self.var_dir().join("valid"))
    }

    pub fn is_valid(&self, path: &StorePath) -> bool {
        self.record_path(path).is_file()
    }

    /// As [`is_valid`](Self::is_valid), and notes that it is still of use.
    pub fn use_valid(&self, path: &StorePath) -> bool {
        let Ok(record) = fs::File::open(self.record_path(path)) else { return false };
        // Without that, it is only removed too early.
        let _ = record.set_modified(SystemTime::now());
        true
    }

    /// All valid paths, and when each was last used.
    pub fn valid(&self) -> io::Result<Vec<(StorePath, SystemTime)>> {
        let mut valid = Vec::new();
        let records = match fs::read_dir(self.var_dir().join("valid")) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(valid),
            records => records?,
        };
        for record in records {
            let record = record?;
            let name = record.file_name().to_string_lossy().into_owned();
            let path = name.strip_suffix(".narinfo").map(StorePath::from_base_name);
            if let Some(Ok(path)) = path {
                valid.push((path, record.metadata()?.modified()?));
            }
        }
        valid.sort();
        Ok(valid)
    }

    /// The paths that nothing needs which was used since `time` or is in
    /// `keep`, each before those that it refers to.
    pub fn unused_since(
        &self,
        time: SystemTime,
        keep: &BTreeSet<StorePath>,
    ) -> io::Result<Vec<(StorePath, SystemTime)>> {
        let is_used = |(path, used): &(StorePath, SystemTime)| *used >= time || keep.contains(path);
        let (used, old): (Vec<_>, Vec<_>) = self.valid()?.into_iter().partition(is_used);
        let needed = self.closure(used.iter().map(|(path, _)| path))?;
        let mut left: BTreeMap<_, _> = old.into_iter().filter(|(path, _)| !needed.contains(path)).collect();
        let mut found = Vec::new();
        while let Some((path, _)) = left.first_key_value() {
            // References first, and so in the end last.
            let mut todo = vec![path.clone()];
            while let Some(path) = todo.last().cloned() {
                let references = self.info(&path).map(|info| info.references).unwrap_or_default();
                let next = references.into_iter().find(|r| left.contains_key(r) && !todo.contains(r));
                if let Some(next) = next {
                    todo.push(next);
                    continue;
                }
                todo.pop();
                found.extend(left.remove_entry(&path));
            }
        }
        found.reverse();
        Ok(found)
    }

    /// Removes a path that no other valid path refers to.
    pub fn remove(&self, path: &StorePath) -> io::Result<()> {
        fs::remove_file(self.record_path(path))?;
        let _ = fs::remove_file(self.var_dir().join("provenance").join(format!("{}.json", path.base_name())));
        nar::remove_tree(&self.real_path(path))
    }

    /// The validity record of `path`, if it is valid.
    pub fn info(&self, path: &StorePath) -> Option<NarInfo> {
        NarInfo::parse(&fs::read_to_string(self.record_path(path)).ok()?).ok()
    }

    /// Marks `info.store_path` valid. Its contents must already be in place
    /// and its references valid.
    pub fn register(&self, info: &NarInfo) -> io::Result<()> {
        if let Some(missing) = info.references.iter().find(|r| **r != info.store_path && !self.is_valid(r)) {
            return Err(io::Error::other(format!(
                "cannot register {}: reference {missing} is not valid",
                info.store_path
            )));
        }
        let rec = self.record_path(&info.store_path);
        let tmp = rec.with_extension("tmp");
        fs::write(&tmp, info.to_text())?;
        fs::rename(&tmp, &rec)
    }

    /// The closure of `paths` under references. All of them must be valid.
    pub fn closure<'a>(
        &self,
        paths: impl IntoIterator<Item = &'a StorePath>,
    ) -> io::Result<BTreeSet<StorePath>> {
        let mut out = BTreeSet::new();
        let mut todo: Vec<StorePath> = paths.into_iter().cloned().collect();
        while let Some(p) = todo.pop() {
            if out.contains(&p) {
                continue;
            }
            let info = self
                .info(&p)
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("{p} is not valid")))?;
            todo.extend(info.references.into_iter().filter(|r| !out.contains(r)));
            out.insert(p);
        }
        Ok(out)
    }
}
