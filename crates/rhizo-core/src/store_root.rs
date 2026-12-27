//! Store roots: a directory holding `nix/store/…`, with rhizo's record of
//! which paths in it are valid.
//!
//! Paths keep their `/nix/store` names, so their hashes don't change, but
//! live under the root on disk (like Nix's chroot stores). A path is *valid*
//! once its record exists in `nix/var/rhizo/valid/<base name>.narinfo`.
//! Records are written last, and only after the path's references are valid,
//! so the valid set is always closed under references.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::StorePath;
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
