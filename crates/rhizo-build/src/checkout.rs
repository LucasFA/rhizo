//! A checkout of nixpkgs, evaluated where it is, with what was changed in it.
//!
//! As a flake it would be copied and hashed first, which takes much longer
//! than what we want to know of it. So nothing here gives real store paths.

use std::fs;
use std::path::{Path, PathBuf};

use rhizo_core::flake_ref::Attrs;
use rhizo_core::json::Json;
use rhizo_core::{base64, flake_lock, hash, nixbase32};

use crate::git::git;
use crate::installable::Pinned;
use crate::source::Flake;

pub struct Checkout {
    pub root: PathBuf,
    /// Its commit, or its path if that is in a store.
    base: String,
    /// The Nix and JSON files that aren't as in the commit, with a hash of
    /// what they have now. Git need not know them.
    changes: Vec<(String, String)>,
}

/// Whether this is the root of a nixpkgs that [`Checkout::find`] is for.
pub fn is_nixpkgs(dir: &Path) -> bool {
    let has = |file: &str| dir.join(file).exists();
    has("flake.nix") && has("pkgs/top-level/all-packages.nix") && (is_in_store(dir) || has(".git"))
}

fn is_in_store(dir: &Path) -> bool {
    dir.starts_with("/nix/store")
}

impl Checkout {
    /// The nixpkgs in a directory, if we can tell what state that is in.
    pub fn find(root: &Path) -> Option<Checkout> {
        if !root.is_absolute() || !is_nixpkgs(root) {
            return None;
        }
        let root = root.to_owned();
        if is_in_store(&root) {
            return Some(Checkout { base: root.to_str()?.to_owned(), root, changes: Vec::new() });
        }
        let head = git(&["rev-parse", "HEAD"], &root).ok()?;
        let status = ["status", "--porcelain", "-z", "--no-renames", "--untracked-files=all"];
        let status = String::from_utf8(git(&status, &root).ok()?).ok()?;
        // ` M pkgs/a.nix`
        let files = status.split('\0').filter_map(|entry| entry.get(3..));
        let files = files.filter(|file| file.ends_with(".nix") || file.ends_with(".json"));
        let now = |file: &str| {
            let bytes = fs::read(root.join(file));
            bytes.map_or("gone".to_owned(), |bytes| nixbase32::encode(&hash::sha256(bytes)))
        };
        let changes = files.map(|file| (file.to_owned(), now(file))).collect();
        Some(Checkout { base: String::from_utf8(head).ok()?.trim().to_owned(), root, changes })
    }

    /// The files that were changed.
    pub fn changed(&self) -> impl Iterator<Item = &str> {
        self.changes.iter().map(|(file, _)| file.as_str())
    }

    /// The checkout as a flake. Its fingerprint is that of the commit and of the
    /// changes in files that `matter`.
    pub fn pinned(&self, matter: impl Fn(&str) -> bool) -> Pinned {
        let changes = self.changes.iter().filter(|(file, _)| matter(file));
        let changes: String = changes.map(|(file, hash)| format!("{file}\0{hash}\0")).collect();
        let state = hash::sha256(format!("{}\0{changes}", self.base));
        let text = |s: &str| Json::String(s.to_owned());
        let locked = Attrs::from([
            ("type".to_owned(), text("path")),
            ("path".to_owned(), text(&self.root.to_string_lossy())),
            ("lastModified".to_owned(), Json::Number("1".into())),
            ("narHash".to_owned(), text(&format!("sha256-{}", base64::encode(&state)))),
        ]);
        let store_path = flake_lock::store_path(&locked).expect("it has a hash").to_string();
        Pinned::new(Flake::known(self.root.clone(), store_path, locked, String::new()))
    }
}
