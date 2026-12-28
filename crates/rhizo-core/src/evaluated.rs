//! What an evaluation came to that is in no store yet: derivations, and the
//! files that they refer to.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};

use crate::narinfo::NarInfo;
use crate::store_path::{self, IngestionMethod};
use crate::{Derivation, StorePath, hash, nar, nixbase32};

#[derive(Debug, Clone)]
pub enum Content {
    /// A copy of a file or directory; of a directory perhaps only some of
    /// what is in it.
    Copy { from: PathBuf, only: Option<HashSet<PathBuf>> },
    /// The bytes of a file, whose hash gives the store path; or that of its
    /// NAR, if `recursive`.
    File { text: Vec<u8>, recursive: bool },
    /// From `builtins.toFile`, or a derivation.
    Text { text: Vec<u8>, references: BTreeSet<StorePath> },
    /// A path in another store, with what it refers to besides itself.
    Stored { from: PathBuf, info: Box<NarInfo>, references: BTreeSet<StorePath> },
}

/// By store path.
#[derive(Debug, Clone, Default)]
pub struct Evaluated {
    pub drvs: HashMap<String, Derivation>,
    pub files: HashMap<String, Content>,
}

impl Evaluated {
    /// What `path` has to have in it, unless it was in a store before.
    pub fn content(&self, path: &StorePath) -> Option<Content> {
        let path = path.to_string();
        if let Some(drv) = self.drvs.get(&path) {
            let references = drv.references().ok()?.into_iter().collect();
            return Some(Content::Text { text: drv.to_aterm().into_bytes(), references });
        }
        self.files.get(&path).cloned()
    }
}

impl Content {
    pub fn references(&self) -> &BTreeSet<StorePath> {
        static NONE: BTreeSet<StorePath> = BTreeSet::new();
        match self {
            Content::Text { references, .. } | Content::Stored { references, .. } => references,
            _ => &NONE,
        }
    }

    /// Writes it to `dest` the way it must be in a store. It is an error if
    /// that isn't `path`, because a file has changed since.
    pub fn write(&self, path: &StorePath, dest: &Path) -> io::Result<NarInfo> {
        let references = self.references();
        let fixed = |recursive: bool, hash: &[u8; 32]| {
            let (method, r) =
                if recursive { (IngestionMethod::Recursive, "r:") } else { (IngestionMethod::Flat, "") };
            let made = store_path::make_fixed_output(path.name(), method, "sha256", hash);
            (made, format!("fixed:{r}sha256:{}", nixbase32::encode(hash)))
        };
        let changed = || {
            nar::remove_tree(dest)?;
            Err(io::Error::other(format!("the files for {path} have changed since evaluation")))
        };
        let (made, ca, (nar_hash, nar_size)) = match self {
            Content::Stored { from, info, .. } => {
                let copied = copy(from, &None, dest)? == (info.nar_hash, info.nar_size);
                return if copied { Ok(NarInfo::clone(info)) } else { changed() };
            }
            Content::Copy { from, only } => {
                let restored = copy(from, only, dest)?;
                let (made, ca) = fixed(true, &restored.0);
                (made, ca, restored)
            }
            Content::File { text, recursive } => {
                let restored = nar::restore(io::Cursor::new(nar::of_file(text)), dest)?;
                let hash = if *recursive { restored.0 } else { hash::sha256(text) };
                let (made, ca) = fixed(*recursive, &hash);
                (made, ca, restored)
            }
            Content::Text { text, .. } => {
                let hash = hash::sha256(text);
                let made = store_path::make_text(path.name(), &hash, references);
                let ca = format!("text:sha256:{}", nixbase32::encode(&hash));
                (made, ca, nar::restore(io::Cursor::new(nar::of_file(text)), dest)?)
            }
        };
        if made.as_ref().ok() != Some(path) {
            return changed();
        }
        Ok(NarInfo {
            store_path: path.clone(),
            url: String::new(),
            compression: "none".into(),
            file_hash: None,
            file_size: None,
            nar_hash,
            nar_size,
            references: references.iter().cloned().collect(),
            deriver: None,
            sigs: Vec::new(),
            ca: Some(ca),
        })
    }
}

/// Gives the hash and size of the NAR.
fn copy(from: &Path, only: &Option<HashSet<PathBuf>>, dest: &Path) -> io::Result<([u8; 32], u64)> {
    let (reader, mut writer) = io::pipe()?;
    std::thread::scope(|s| {
        let dump = s.spawn(move || {
            let mut keep = |p: &Path| only.as_ref().is_none_or(|only| only.contains(p));
            nar::dump_some(from, &mut writer, &mut keep)
        });
        let restored = nar::restore(io::BufReader::new(reader), dest);
        dump.join().expect("no panic").and(restored)
    })
}
