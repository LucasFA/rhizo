//! Installed packages (`rhizo install`, `remove`, `undo`).
//!
//! A profile is a directory with a store root, `store`, and one directory for
//! every state that the profile had, its generations: `generations/<number>`.
//! These never change. The link `current` says which one counts, so undoing
//! is replacing a link, and nobody ever sees half a change.
//!
//! `current/bin` is for the `PATH`. It has a script for each program, since
//! programs only work with the store root in `/nix/store` (see [`run`]).

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use rhizo_core::json::{self, Json};
use rhizo_core::store_root::StoreRoot;
use rhizo_core::{StorePath, nar};

use crate::index::parse_attr;
use crate::installable::Origin;
use crate::{BuildError, clean, own_dir, run};

pub struct Profile {
    dir: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Package {
    /// Unique in a generation.
    pub name: String,
    /// What was asked for, and is again to upgrade it.
    pub installable: String,
    /// The flake with its revision, if it is from one.
    pub locked: Option<String>,
    pub drv: StorePath,
    pub paths: Vec<StorePath>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Generation {
    pub number: u64,
    /// The one that was changed, which undoing goes back to.
    pub parent: Option<u64>,
    /// In seconds since 1970.
    pub created: u64,
    /// The command that made it.
    pub change: String,
    pub packages: Vec<Package>,
    /// The names of all programs, and where they are.
    pub programs: BTreeMap<String, String>,
}

fn name_of(drv: &StorePath) -> &str {
    drv.name().strip_suffix(".drv").unwrap_or(drv.name())
}

fn error<T>(code: &'static str, message: impl Into<String>) -> Result<T, BuildError> {
    Err(BuildError::Profile { code, message: message.into() })
}

impl Package {
    /// The name is the last one of the attribute path, or else the package's.
    pub fn new(origin: &Origin, drv: StorePath, paths: Vec<StorePath>) -> Self {
        let Origin { installable, locked } = origin;
        let attr = installable.split_once('#').map(|(_, attr)| attr.split('^').next().unwrap_or_default());
        let last = attr.and_then(parse_attr).and_then(|mut path| path.pop());
        let name = last
            .filter(|name| name != "default")
            .unwrap_or_else(|| run::name_without_version(name_of(&drv)).to_owned());
        Self { name, installable: installable.clone(), locked: locked.clone(), drv, paths }
    }

    /// Empty if it says none.
    pub fn version(&self) -> &str {
        let name = name_of(&self.drv);
        name[run::name_without_version(name).len()..].trim_start_matches('-')
    }

    fn to_json(&self) -> Json {
        object([
            ("name", string(&self.name)),
            ("installable", string(&self.installable)),
            ("locked", self.locked.as_deref().map_or(Json::Null, string)),
            ("drv", string(&self.drv.to_string())),
            ("paths", Json::Array(self.paths.iter().map(|p| string(&p.to_string())).collect())),
        ])
    }

    fn from_json(v: &Json) -> Option<Self> {
        let text = |key: &str| v.get(key)?.as_str().map(str::to_owned);
        let path = |v: &Json| StorePath::parse(v.as_str()?).ok();
        Some(Self {
            name: text("name")?,
            installable: text("installable")?,
            locked: text("locked"),
            drv: path(v.get("drv")?)?,
            paths: v.get("paths")?.as_array()?.iter().map(path).collect::<Option<_>>()?,
        })
    }
}

/// The packages in `new` that `old` doesn't have like this, each with the one
/// it replaces.
pub fn changes<'a>(old: &'a [Package], new: &'a [Package]) -> Vec<(Option<&'a Package>, &'a Package)> {
    let pairs = new.iter().map(|n| (old.iter().find(|o| o.name == n.name), n));
    pairs.filter(|(o, n)| o.is_none_or(|o| o.paths != n.paths)).collect()
}

impl Generation {
    pub fn to_json(&self) -> Json {
        let number = |n: u64| Json::Number(n.to_string());
        let programs = self.programs.iter().map(|(name, path)| (name.clone(), string(path))).collect();
        object([
            ("number", number(self.number)),
            ("parent", self.parent.map_or(Json::Null, number)),
            ("created", number(self.created)),
            ("change", string(&self.change)),
            ("packages", Json::Array(self.packages.iter().map(Package::to_json).collect())),
            ("programs", Json::Object(programs)),
        ])
    }

    fn from_json(v: &Json) -> Option<Self> {
        let programs = v.get("programs")?.as_object()?.iter();
        Some(Self {
            number: v.get("number")?.as_u64()?,
            parent: v.get("parent")?.as_u64(),
            created: v.get("created")?.as_u64()?,
            change: v.get("change")?.as_str()?.to_owned(),
            packages: v.get("packages")?.as_array()?.iter().map(Package::from_json).collect::<Option<_>>()?,
            programs: programs
                .map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned())))
                .collect::<Option<_>>()?,
        })
    }
}

fn string(s: &str) -> Json {
    Json::String(s.to_owned())
}

fn object<const N: usize>(entries: [(&str, Json); N]) -> Json {
    Json::Object(entries.into_iter().map(|(k, v)| (k.to_owned(), v)).collect())
}

/// For a shell.
fn quoted(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

impl Profile {
    /// Without a directory, the user's own profile.
    pub fn new(dir: Option<&str>) -> Result<Self, BuildError> {
        let dir = match dir {
            Some(dir) => std::path::absolute(dir)?,
            None => own_dir("XDG_DATA_HOME", ".local/share", "")?,
        };
        Ok(Self { dir })
    }

    pub fn store_dir(&self) -> PathBuf {
        self.dir.join("store")
    }

    /// The directory for the `PATH`.
    pub fn bin(&self) -> PathBuf {
        self.dir.join("current/bin")
    }

    pub fn directory(&self, number: u64) -> PathBuf {
        self.dir.join("generations").join(number.to_string())
    }

    pub(crate) fn manifest(&self, number: u64) -> PathBuf {
        self.directory(number).join("manifest.json")
    }

    /// `None` if nothing was ever installed.
    pub fn current(&self) -> Result<Option<Generation>, BuildError> {
        let target = match fs::read_link(self.dir.join("current")) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            target => target?,
        };
        let number = target.file_name().and_then(|n| n.to_str()?.parse().ok());
        let Some(number) = number else {
            return error(
                "profile.broken",
                format!("{} leads elsewhere", self.dir.join("current").display()),
            );
        };
        self.load(number).map(Some)
    }

    fn load(&self, number: u64) -> Result<Generation, BuildError> {
        let file = self.manifest(number);
        let text = match fs::read_to_string(&file) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return error("profile.none", format!("there is no generation {number}"));
            }
            text => text?,
        };
        match json::parse(&text).ok().as_ref().and_then(Generation::from_json) {
            Some(generation) => Ok(generation),
            None => error("profile.broken", format!("{} is not a manifest", file.display())),
        }
    }

    /// Every generation there is, oldest first.
    pub fn generations(&self) -> Result<Vec<Generation>, BuildError> {
        let entries = match fs::read_dir(self.dir.join("generations")) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            entries => entries?,
        };
        let names = entries.map(|e| Ok(e?.file_name())).collect::<io::Result<Vec<_>>>()?;
        let mut numbers: Vec<u64> = names.iter().filter_map(|n| n.to_str()?.parse().ok()).collect();
        numbers.sort_unstable();
        numbers.into_iter().map(|n| self.load(n)).collect()
    }

    /// Makes a generation with other packages the current one. Fails if that
    /// is no longer `base`. If the packages are the same, nothing happens, even
    /// if their flake has another revision.
    pub fn change(
        &self,
        base: Option<&Generation>,
        change: &str,
        packages: Vec<Package>,
    ) -> Result<Generation, BuildError> {
        let programs = self.programs(&packages)?;
        let empty;
        let base = match base {
            Some(base) => base,
            None => {
                // So that also the first change can be undone.
                empty = self.write(0, None, "nothing installed", Vec::new(), BTreeMap::new())?;
                &empty
            }
        };
        let same = |(a, b): (&Package, &Package)| {
            (&a.name, &a.installable, &a.drv, &a.paths) == (&b.name, &b.installable, &b.drv, &b.paths)
        };
        let same = base.packages.len() == packages.len() && base.packages.iter().zip(&packages).all(same);
        if same && self.current()?.is_some_and(|c| c.number == base.number) {
            return Ok(base.clone());
        }
        let last = self.generations()?.last().map_or(0, |g| g.number);
        let new = self.write(last + 1, Some(base.number), change, packages, programs)?;
        if self.current()?.map_or(0, |c| c.number) != base.number {
            nar::remove_tree(&self.directory(new.number))?;
            return error("profile.changed", "the profile was changed by somebody else in the meantime");
        }
        self.switch(new.number)?;
        Ok(new)
    }

    /// Goes back to what was before the current generation, or to another one.
    pub fn undo(&self, to: Option<u64>) -> Result<Generation, BuildError> {
        let current = self.current()?;
        let Some(number) = to.or_else(|| current.as_ref()?.parent) else {
            return error("profile.none", "there is nothing to undo");
        };
        let generation = self.load(number)?;
        self.switch(number)?;
        Ok(generation)
    }

    fn switch(&self, number: u64) -> Result<(), BuildError> {
        let link = self.dir.join("current");
        // When a generation was last of use counts for `rhizo clean`.
        if let Some(old) = self.current()? {
            clean::mark_used(&self.manifest(old.number));
        }
        let new = self.dir.join(format!(".current-{}", std::process::id()));
        let _ = fs::remove_file(&new);
        symlink(Path::new("generations").join(number.to_string()), &new)?;
        Ok(fs::rename(&new, link)?)
    }

    fn write(
        &self,
        number: u64,
        parent: Option<u64>,
        change: &str,
        packages: Vec<Package>,
        programs: BTreeMap<String, String>,
    ) -> Result<Generation, BuildError> {
        let created = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        let generation =
            Generation { number, parent, created, change: change.to_owned(), packages, programs };
        let dir = self.directory(number);
        let new = dir.with_file_name(format!(".new-{}", std::process::id()));
        fs::create_dir_all(new.join("bin"))?;
        let rhizo = std::env::current_exe()?;
        for (name, path) in &generation.programs {
            // If rhizo is not there any more, then perhaps elsewhere.
            let script = format!(
                "#!/bin/sh\nrhizo={}\n[ -x \"$rhizo\" ] || rhizo=rhizo\nexec \"$rhizo\" run --store-root={} {} -- \"$@\"\n",
                quoted(&rhizo.to_string_lossy()),
                quoted(&self.store_dir().to_string_lossy()),
                quoted(path)
            );
            let file = new.join("bin").join(name);
            fs::write(&file, script)?;
            fs::set_permissions(&file, fs::Permissions::from_mode(0o755))?;
        }
        fs::write(new.join("manifest.json"), generation.to_json().dump() + "\n")?;
        // Fails if there is one, unless it is the empty one, which is always
        // the same.
        if let Err(e) = fs::rename(&new, &dir) {
            nar::remove_tree(&new)?;
            if !dir.exists() {
                return Err(e.into());
            }
            if number > 0 {
                return error("profile.changed", "the profile is being changed by somebody else");
            }
        }
        Ok(generation)
    }

    /// The programs of all packages. Two can't have the same one.
    fn programs(&self, packages: &[Package]) -> Result<BTreeMap<String, String>, BuildError> {
        let store = StoreRoot::new(self.store_dir());
        let mut all: BTreeMap<String, (&str, String)> = BTreeMap::new();
        for package in packages {
            for dir in run::programs(&store, package.paths.iter().cloned()) {
                let entries = match fs::read_dir(run::real(&store, Path::new(&dir))) {
                    // Not every package has programs, or is a directory.
                    Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => {
                        continue;
                    }
                    entries => entries?,
                };
                for entry in entries {
                    let name = entry?.file_name();
                    let Some(name) = name.to_str().filter(|n| !n.starts_with('.')) else { continue };
                    let path = format!("{dir}/{name}");
                    if !run::real(&store, Path::new(&path)).is_file() {
                        continue;
                    }
                    match all.get(name) {
                        None => {
                            all.insert(name.to_owned(), (&package.name, path));
                        }
                        // Of its own, or the same by way of two packages.
                        Some((other, old)) if *other == package.name || *old == path => {}
                        Some((other, _)) => {
                            let message = format!("both {other} and {} have a program {name}", package.name);
                            return error("profile.conflict", message);
                        }
                    }
                }
            }
        }
        Ok(all.into_iter().map(|(name, (_, path))| (name, path)).collect())
    }
}
