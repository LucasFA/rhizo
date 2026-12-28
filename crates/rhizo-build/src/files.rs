//! Which package has a file: from the lists of files that binary caches keep,
//! without downloading any package.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use rhizo_cache::BinaryCache;
use rhizo_core::StorePath;
use rhizo_core::json::Json;

use crate::BuildError;
use crate::clean::mark_used;
use crate::index::{Entry, Index};

/// The packages of a set are left out if there are more. Those are the
/// packages of programming languages and TeX, which are mostly libraries for
/// the language itself.
const LARGE_SET: usize = 3000;

/// How many paths to ask about between reports of progress.
const CHUNK: usize = 5000;

/// The files of an index's packages that others may look for.
pub struct Files {
    /// For each store path a line with its base name and its files, separated
    /// by tabs.
    body: String,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Counts {
    /// Paths with files.
    pub paths: usize,
    pub files: usize,
}

/// A file that was looked for.
#[derive(Debug, PartialEq, Eq)]
pub struct Found {
    pub file: String,
    pub path: StorePath,
    /// The attributes and outputs that have this path, the best one first.
    pub attrs: Vec<(String, String)>,
}

/// The list for the index in `file`.
pub fn file(index: &Path) -> PathBuf {
    index.with_extension("files")
}

/// Programs, and what other packages are built with.
fn is_wanted(path: &str) -> bool {
    let (dir, name) = path.rsplit_once('/').unwrap_or(("", path));
    let ends = |all: &[&str]| all.iter().any(|end| name.ends_with(end));
    match dir {
        "bin" | "sbin" => !name.starts_with('.'),
        "include" => true,
        _ if dir.starts_with("include/") => true,
        "share/applications" => ends(&[".desktop"]),
        _ => {
            let is_lib = dir == "lib" && (ends(&[".so", ".a"]) || name.contains(".so."));
            is_lib || ends(&[".pc", ".cmake"])
        }
    }
}

/// The wanted files in a list, separated by tabs.
fn wanted(listing: &Json) -> String {
    fn walk(entry: &Json, path: &mut String, out: &mut String) {
        let Some(entries) = entry.get("entries").and_then(Json::as_object) else {
            // Nobody will look for a name with a tab in it.
            if is_wanted(path) && !path.contains(['\t', '\n']) {
                out.push('\t');
                out.push_str(path);
            }
            return;
        };
        for (name, entry) in entries {
            let len = path.len();
            if len > 0 {
                path.push('/');
            }
            path.push_str(name);
            walk(entry, path, out);
            path.truncate(len);
        }
    }
    let mut out = String::new();
    if let Some(root) = listing.get("root") {
        walk(root, &mut String::new(), &mut out);
    }
    out
}

/// Whether someone who asks for `query` means `file`: the end of its path, or
/// only its name.
fn is_meant(file: &str, query: &str) -> bool {
    file.strip_suffix(query).is_some_and(|before| before.is_empty() || before.ends_with('/'))
}

impl Files {
    /// Asks `cache` for the files of the packages in `index`. Also returns the
    /// number of paths that it has no list for.
    pub fn build(
        index: &Index,
        cache: &BinaryCache,
        mut on_progress: impl FnMut(usize, usize),
    ) -> Result<(Files, usize), BuildError> {
        let mut sizes: HashMap<&str, usize> = HashMap::new();
        let set = |attr: &'_ str| attr.find('.').unwrap_or(0);
        for (attr, _) in index.entries() {
            *sizes.entry(&attr[..set(attr)]).or_default() += 1;
        }
        let mut paths = BTreeSet::new();
        for (attr, entry) in index.entries() {
            let name = &attr[..set(attr)];
            if let (Entry::Package { outputs, .. }, true) =
                (entry, name.is_empty() || sizes[name] <= LARGE_SET)
            {
                paths.extend(outputs.into_iter().filter(|(name, _)| name != "debug").map(|(_, path)| path));
            }
        }
        let paths: Vec<StorePath> = paths.into_iter().collect();
        let (mut body, mut unknown) = (String::new(), 0);
        for (i, chunk) in paths.chunks(CHUNK).enumerate() {
            on_progress(i * CHUNK, paths.len());
            for (path, files) in chunk.iter().zip(cache.listings(chunk, wanted)?) {
                match files {
                    None => unknown += 1,
                    Some(files) if files.is_empty() => {}
                    Some(files) => {
                        body.push_str(&path.base_name());
                        body.push_str(&files);
                        body.push('\n');
                    }
                }
            }
        }
        on_progress(paths.len(), paths.len());
        Ok((Files { body }, unknown))
    }

    pub fn counts(&self) -> Counts {
        let count = |c| self.body.bytes().filter(|b| *b == c).count();
        Counts { paths: count(b'\n'), files: count(b'\t') }
    }

    /// Writes the list in one step, so that readers never see half of it.
    pub fn save(&self, file: &Path) -> Result<(), BuildError> {
        let tmp = file.with_extension(format!("files{}", std::process::id()));
        fs::write(&tmp, &self.body)?;
        Ok(fs::rename(&tmp, file)?)
    }

    pub fn load(file: &Path) -> Result<Option<Files>, BuildError> {
        match fs::read_to_string(file) {
            Ok(body) => {
                mark_used(file);
                Ok(Some(Files { body }))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// The packages with a file such as `rg`, `bin/rg` or `/usr/include/zlib.h`.
    /// First come short paths, programs, and packages with short names.
    pub fn find(&self, query: &str, index: &Index) -> Vec<Found> {
        let query = query.strip_prefix("/usr/").unwrap_or(query).trim_start_matches('/');
        let mut files: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for line in self.body.lines().filter(|line| line.contains(query)) {
            let mut parts = line.split('\t');
            let base = parts.next().unwrap_or_default();
            let meant: Vec<&str> = parts.filter(|file| is_meant(file, query)).collect();
            if !meant.is_empty() {
                files.insert(base, meant);
            }
        }
        let mut attrs = index.attrs_of(&files.keys().copied().collect());
        let mut found = Vec::new();
        for (base, files) in files {
            let Ok(path) = StorePath::from_base_name(base) else { continue };
            let mut attrs = attrs.remove(base).unwrap_or_default();
            attrs.sort_by_key(|(attr, _)| (attr.contains('.'), attr.len(), *attr));
            let attrs: Vec<_> = attrs.into_iter().map(|(a, o)| (a.to_owned(), o.to_owned())).collect();
            found.extend(files.into_iter().map(|file| Found {
                file: file.to_owned(),
                path: path.clone(),
                attrs: attrs.clone(),
            }));
        }
        found.sort_by_cached_key(|f| {
            let attr = f.attrs.first().map_or("", |(attr, _)| attr).to_owned();
            let depth = f.file.matches('/').count();
            (depth, !f.file.starts_with("bin/"), attr.contains('.'), attr.len(), attr, f.file.clone())
        });
        found
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_worth_keeping() {
        let list = r#"{"version":1,"root":{"type":"directory","entries":{
            "bin":{"type":"directory","entries":{
                "rg":{"type":"regular"},".rg-wrapped":{"type":"regular"},"g\tg":{"type":"regular"}}},
            "lib":{"type":"symlink","target":"lib64"},
            "share":{"type":"directory","entries":{
                "doc":{"type":"directory","entries":{"README":{"type":"regular"}}},
                "pkgconfig":{"type":"directory","entries":{"z.pc":{"type":"regular"}}}}}}}}"#;
        let list = rhizo_core::json::parse(list).unwrap();
        assert_eq!(wanted(&list), "\tbin/rg\tshare/pkgconfig/z.pc");
        for (path, is) in [
            ("lib/libz.so.1.3", true),
            ("lib/python3/x.so", false),
            ("include/sys/a.h", true),
            ("lib/cmake/Qt6/Qt6Config.cmake", true),
        ] {
            assert_eq!(is_wanted(path), is, "{path}");
        }
        assert!(is_meant("bin/rg", "rg") && is_meant("bin/rg", "bin/rg"));
        assert!(!is_meant("bin/org", "rg") && !is_meant("bin/rg", "in/rg"));
    }
}
