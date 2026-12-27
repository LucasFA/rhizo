//! Realising derivations: deciding, for every output needed, whether it is
//! already valid, can be substituted, must be imported from the host store,
//! or must be built, and then doing it.
//!
//! [`Planner`] produces a [`Plan`] without changing anything; [`apply`]
//! carries it out in order. Steps are ordered so that every step's inputs
//! are valid before it runs.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use rhizo_cache::keys::PublicKey;
use rhizo_cache::substitute::{self, Planned};
use rhizo_cache::{BinaryCache, CacheError};
use rhizo_core::derivation::{Derivation, DrvError, DrvHasher};
use rhizo_core::narinfo::NarInfo;
use rhizo_core::store::read_drv;
use rhizo_core::store_root::StoreRoot;
use rhizo_core::{StorePath, nar};

use crate::sandbox::{self, BuildJob, Sandbox};
use crate::{BuildError, host};

#[derive(Debug, Clone)]
pub enum Step {
    /// Download from the binary cache.
    Substitute(Planned),
    /// Copy from the host's `/nix/store` (sources nobody has uploaded).
    Import(NarInfo),
    /// Run the builder.
    Build(Box<BuildStep>),
}

#[derive(Debug, Clone)]
pub struct BuildStep {
    pub drv_path: StorePath,
    pub drv: Derivation,
    pub outputs: BTreeMap<String, StorePath>,
    /// The declared inputs: the outputs it uses from input derivations, and
    /// its input sources.
    pub needs: BTreeSet<StorePath>,
}

#[derive(Debug, Clone, Default)]
pub struct Plan {
    pub steps: Vec<Step>,
    /// For each target: its derivation and the output paths wanted.
    pub targets: Vec<(StorePath, BTreeMap<String, StorePath>)>,
}

impl Plan {
    pub fn substitutions(&self) -> impl Iterator<Item = &Planned> {
        self.steps.iter().filter_map(|s| if let Step::Substitute(p) = s { Some(p) } else { None })
    }

    pub fn imports(&self) -> impl Iterator<Item = &NarInfo> {
        self.steps.iter().filter_map(|s| if let Step::Import(i) = s { Some(i) } else { None })
    }

    pub fn builds(&self) -> impl Iterator<Item = &BuildStep> {
        self.steps.iter().filter_map(|s| if let Step::Build(b) = s { Some(&**b) } else { None })
    }
}

type Loader = fn(&str) -> Result<Derivation, DrvError>;

pub struct Planner<'a> {
    cache: &'a BinaryCache,
    keys: &'a [PublicKey],
    store: &'a StoreRoot,
    sandbox: &'a Sandbox,
    /// Derivations to build even if their outputs could be substituted.
    rebuild: BTreeSet<StorePath>,
    hasher: DrvHasher<Loader>,
    /// Paths that are valid, or will be once the steps so far have run.
    planned: HashSet<StorePath>,
    scheduled_builds: HashSet<StorePath>,
    plan: Plan,
}

impl<'a> Planner<'a> {
    pub fn new(
        cache: &'a BinaryCache,
        keys: &'a [PublicKey],
        store: &'a StoreRoot,
        sandbox: &'a Sandbox,
    ) -> Self {
        Self {
            cache,
            keys,
            store,
            sandbox,
            rebuild: BTreeSet::new(),
            hasher: DrvHasher::new(read_drv as Loader),
            planned: HashSet::new(),
            scheduled_builds: HashSet::new(),
            plan: Plan::default(),
        }
    }

    /// Build `drv` itself rather than substituting its outputs.
    pub fn rebuild(&mut self, drv: StorePath) {
        self.rebuild.insert(drv);
    }

    pub fn finish(self) -> Plan {
        self.plan
    }

    fn is_ready(&self, p: &StorePath) -> bool {
        self.planned.contains(p) || self.store.is_valid(p)
    }

    fn merge(&mut self, sub: substitute::Plan) {
        for p in sub.fetch {
            if self.planned.insert(p.info.store_path.clone()) {
                self.plan.steps.push(Step::Substitute(p));
            }
        }
    }

    /// Plans for `target`'s outputs to be valid.
    pub fn add_target(&mut self, target: &host::Target) -> Result<(), BuildError> {
        let outs = self.need_outputs(&target.drv_path, &target.outputs)?;
        self.plan.targets.push((target.drv_path.clone(), outs));
        Ok(())
    }

    /// Plans for a path that isn't built here (a source, the sandbox shell):
    /// substitute it, or else import it from the host store.
    pub fn need_path(&mut self, path: &StorePath) -> Result<(), BuildError> {
        if self.is_ready(path) {
            return Ok(());
        }
        match substitute::plan(self.cache, self.keys, self.store, std::slice::from_ref(path)) {
            Ok(sub) => {
                self.merge(sub);
                return Ok(());
            }
            Err(CacheError::NotFound { .. } | CacheError::Untrusted { .. }) => {}
            Err(e) => return Err(e.into()),
        }
        let info = host::path_info(path)?;
        for r in &info.references {
            if r != path {
                self.need_path(r)?;
            }
        }
        self.planned.insert(path.clone());
        self.plan.steps.push(Step::Import(info));
        Ok(())
    }

    /// Plans for the given outputs (all if empty) of `drv_path` to be valid,
    /// and returns their paths.
    fn need_outputs(
        &mut self,
        drv_path: &StorePath,
        wanted: &BTreeSet<String>,
    ) -> Result<BTreeMap<String, StorePath>, BuildError> {
        let drv = read_drv(&drv_path.to_string())?;
        let name = drv_path.drv_name().expect("a .drv path");
        let all = self.hasher.output_paths(&drv, name)?;
        if let Some(bad) = wanted.iter().find(|o| !all.contains_key(*o)) {
            return Err(BuildError::Usage(format!("{drv_path} has no output {bad:?}")));
        }
        let outs: BTreeMap<String, StorePath> = all
            .iter()
            .filter(|(o, _)| wanted.is_empty() || wanted.contains(*o))
            .map(|(o, p)| (o.clone(), p.clone()))
            .collect();
        let missing: Vec<StorePath> = outs.values().filter(|p| !self.is_ready(p)).cloned().collect();
        if missing.is_empty() {
            return Ok(outs);
        }
        if !self.rebuild.contains(drv_path) {
            match substitute::plan(self.cache, self.keys, self.store, &missing) {
                Ok(sub) => {
                    self.merge(sub);
                    return Ok(outs);
                }
                Err(CacheError::NotFound { .. } | CacheError::Untrusted { .. }) => {}
                Err(e) => return Err(e.into()),
            }
        }
        if self.scheduled_builds.contains(drv_path) {
            return Ok(outs);
        }

        // Build it. Nix builds every output of a derivation at once.
        let mut needs = BTreeSet::new();
        for (input, input_outs) in &drv.input_drvs {
            let input = StorePath::parse(input).map_err(DrvError::from)?;
            needs.extend(self.need_outputs(&input, input_outs)?.into_values());
        }
        for src in &drv.input_srcs {
            let src = StorePath::parse(src).map_err(DrvError::from)?;
            self.need_path(&src)?;
            needs.insert(src);
        }
        // The sandbox shell must be present too, but it is not a declared
        // input: it is mounted, not scanned for (as in Nix).
        if let Some((shell, _)) = &self.sandbox.shell {
            self.need_path(shell)?;
        }
        self.scheduled_builds.insert(drv_path.clone());
        self.planned.extend(all.values().cloned());
        self.plan.steps.push(Step::Build(Box::new(BuildStep {
            drv_path: drv_path.clone(),
            drv,
            outputs: all,
            needs,
        })));
        Ok(outs)
    }
}

/// Something that happened while applying a plan.
#[derive(Debug, Clone)]
pub enum Event<'a> {
    Fetching { path: &'a StorePath, file_size: Option<u64> },
    Importing { path: &'a StorePath },
    Building { drv: &'a StorePath },
    Log { drv: &'a StorePath, line: &'a str },
    Valid { path: &'a StorePath, nar_size: u64 },
}

/// Carries out `plan`, step by step.
pub fn apply(
    cache: &BinaryCache,
    store: &StoreRoot,
    sandbox: &Sandbox,
    plan: &Plan,
    mut on_event: impl FnMut(Event<'_>) + Send,
) -> Result<(), BuildError> {
    store.prepare()?;
    for step in &plan.steps {
        match step {
            Step::Substitute(p) => substitute::install(cache, store, p, |e| match e {
                substitute::Event::Fetching { path, file_size } => {
                    on_event(Event::Fetching { path, file_size })
                }
                substitute::Event::Valid { path, nar_size } => on_event(Event::Valid { path, nar_size }),
            })?,
            Step::Import(info) => {
                let path = &info.store_path;
                if store.is_valid(path) {
                    continue;
                }
                on_event(Event::Importing { path });
                let dest = store.real_path(path);
                nar::remove_tree(&dest)?;
                host::copy_path(info, &dest)?;
                store.register(info)?;
                on_event(Event::Valid { path, nar_size: info.nar_size });
            }
            Step::Build(b) => {
                if b.outputs.values().all(|o| store.is_valid(o)) {
                    continue;
                }
                on_event(Event::Building { drv: &b.drv_path });
                let inputs = store.closure(&b.needs)?;
                let mut visible = inputs.clone();
                if let Some((shell, _)) = &sandbox.shell {
                    visible.extend(store.closure([shell])?);
                }
                let job = BuildJob {
                    drv_path: &b.drv_path,
                    drv: &b.drv,
                    outputs: &b.outputs,
                    inputs: &inputs,
                    visible: &visible,
                };
                let drv = &b.drv_path;
                let infos = sandbox::build(store, sandbox, &job, |line| on_event(Event::Log { drv, line }))?;
                for i in &infos {
                    on_event(Event::Valid { path: &i.store_path, nar_size: i.nar_size });
                }
            }
        }
    }
    Ok(())
}
