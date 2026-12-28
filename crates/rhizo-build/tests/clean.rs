//! Removing what wasn't used for some time, and nothing else.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rhizo_build::clean::{Cleaned, Kind, clean_in};
use rhizo_core::narinfo::NarInfo;
use rhizo_core::store_root::StoreRoot;
use rhizo_core::{StorePath, nar};

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = nar::remove_tree(&self.0);
    }
}

fn path(name: &str) -> StorePath {
    StorePath::from_parts([name.len() as u8; 20], name).unwrap()
}

fn add(store: &StoreRoot, name: &str, references: &[&str]) {
    let real = store.real_path(&path(name));
    fs::create_dir_all(&real).unwrap();
    fs::write(real.join("file"), name).unwrap();
    let references: Vec<String> = references.iter().map(|r| path(r).base_name()).collect();
    let text = format!(
        "StorePath: {}\nURL: x\nCompression: none\nNarHash: sha256:{}\nNarSize: 1\nReferences: {}\n",
        path(name),
        "0".repeat(52),
        references.join(" ")
    );
    store.register(&NarInfo::parse(&text).unwrap()).unwrap();
}

fn names(cleaned: &Cleaned) -> Vec<String> {
    let name = |p: &Path| p.file_name().unwrap().to_string_lossy().into_owned();
    let mut names: Vec<String> = cleaned
        .removed
        .iter()
        .map(|i| {
            let name = name(&i.path);
            if i.kind == Kind::Build && name.len() > 33 { name[33..].to_owned() } else { name }
        })
        .collect();
    names.sort();
    names
}

#[test]
fn only_what_is_not_used() {
    let dir = std::env::temp_dir().join(format!("rhizo-clean-{}", std::process::id()));
    let dir = TempDir(dir);
    let write = |name: &str| {
        let file = dir.0.join(name);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, "text").unwrap();
    };
    let age = Duration::from_millis(1500);
    assert!(names(&clean_in(&dir.0, age, false).unwrap()).is_empty());

    for name in ["sources/old-source/a", "sources/old.json", "index/old.tsv", "index/used.tsv"] {
        write(name);
    }
    let store = StoreRoot::new(dir.0.join("store"));
    store.prepare().unwrap();
    // `app` needs `lib`; `other-tool` needs `other-library` and `lib`.
    add(&store, "lib", &["lib"]);
    add(&store, "app-1", &["lib"]);
    add(&store, "other-library", &["lib"]);
    add(&store, "other-tool", &["other-library", "lib"]);
    write("store/nix/var/rhizo/logs/a.log");
    write("store/nix/store/unfinished");

    std::thread::sleep(Duration::from_secs(2));
    write("sources/new.json");
    write("index/used.tsv");
    assert!(store.use_valid(&path("app-1")));
    let old = ["a.log", "old-source", "old.json", "old.tsv", "other-library", "other-tool", "unfinished"];
    assert_eq!(names(&clean_in(&dir.0, age, true).unwrap()), old);
    assert!(store.is_valid(&path("other-tool")) && dir.0.join("index/old.tsv").exists());

    let cleaned = clean_in(&dir.0, age, false).unwrap();
    assert_eq!(names(&cleaned), old);
    let at =
        |name: &str| cleaned.removed.iter().position(|i| i.path.to_string_lossy().ends_with(name)).unwrap();
    assert!(at("other-tool") < at("other-library"), "a path goes before what it refers to");
    assert!(cleaned.removed.iter().all(|i| !i.path.exists()));
    assert_eq!(cleaned.kept.len(), 4);
    for name in ["lib", "app-1"] {
        assert!(store.is_valid(&path(name)) && store.real_path(&path(name)).join("file").exists());
    }
    assert!(names(&clean_in(&dir.0, age, false).unwrap()).is_empty());
}
