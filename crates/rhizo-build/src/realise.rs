//! Realising derivations: deciding, for every output needed, whether it is
//! already valid, can be substituted, must be imported from the host store,
//! or must be built, and then doing it.
//!
//! [`Planner`] produces a [`Plan`] without changing anything; [`apply`]
//! carries it out, running steps that don't depend on each other at the
//! same time. Steps are listed after the steps that provide their inputs.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Mutex;

use rhizo_cache::keys::PublicKey;
use rhizo_cache::substitute::{self, Planned};
use rhizo_cache::{BinaryCache, CacheError};
use rhizo_core::derivation::{Derivation, DrvError, DrvHasher};
use rhizo_core::evaluated::{Content, Evaluated};
use rhizo_core::narinfo::NarInfo;
use rhizo_core::store::read_drv;
use rhizo_core::store_root::StoreRoot;
use rhizo_core::tasks::{self, Task};
use rhizo_core::{StorePath, nar};

use crate::kill::Group;
use crate::sandbox::{self, BuildJob, Sandbox};
use crate::{BuildError, host};

#[derive(Debug, Clone)]
pub enum Step {
    /// Download from the binary cache.
    Substitute(Planned),
    /// Write what evaluation gave.
    Add(StorePath, Content),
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

    pub fn additions(&self) -> impl Iterator<Item = &StorePath> {
        self.steps.iter().filter_map(|s| if let Step::Add(path, _) = s { Some(path) } else { None })
    }

    pub fn builds(&self) -> impl Iterator<Item = &BuildStep> {
        self.steps.iter().filter_map(|s| if let Step::Build(b) = s { Some(&**b) } else { None })
    }
}

type Loader<'a> = Box<dyn FnMut(&str) -> Result<Derivation, DrvError> + 'a>;

/// Reads a derivation from `store`, or else from the host store.
pub(crate) fn load_drv(store: &StoreRoot, path: &str) -> Result<Derivation, DrvError> {
    let p = StorePath::parse(path)?;
    if store.is_valid(&p) { read_drv(&store.real_path(&p).to_string_lossy()) } else { read_drv(path) }
}

pub struct Planner<'a> {
    cache: &'a BinaryCache,
    keys: &'a [PublicKey],
    store: &'a StoreRoot,
    sandbox: &'a Sandbox,
    /// Derivations to build even if their outputs could be substituted.
    rebuild: BTreeSet<StorePath>,
    evaluated: &'a Evaluated,
    hasher: DrvHasher<Loader<'a>>,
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
        evaluated: &'a Evaluated,
    ) -> Self {
        let load = |p: &str| match evaluated.drvs.get(p) {
            Some(drv) => Ok(drv.clone()),
            None => load_drv(store, p),
        };
        Self {
            cache,
            keys,
            store,
            sandbox,
            rebuild: BTreeSet::new(),
            evaluated,
            hasher: DrvHasher::new(Box::new(load)),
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
        self.planned.contains(p) || self.store.use_valid(p)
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
        if let Some(content) = self.evaluated.content(path) {
            for r in content.references() {
                self.need_path(r)?;
            }
            self.planned.insert(path.clone());
            self.plan.steps.push(Step::Add(path.clone(), content));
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
        let drv = match self.evaluated.drvs.get(&drv_path.to_string()) {
            Some(drv) => drv.clone(),
            None => load_drv(self.store, &drv_path.to_string())?,
        };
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
        self.sandbox.check(drv_path, &drv)?;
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

/// The tasks that carry out a plan, for [`tasks::run`].
enum Work<'a> {
    Download(&'a Planned),
    Install(&'a Planned),
    Add(&'a StorePath, &'a Content),
    Import(&'a NarInfo),
    Build(&'a BuildStep),
}

/// Limits for [`tasks::run`], by [`Task::kind`]: downloads, installs and
/// imports, builds.
const DOWNLOAD: usize = 0;
const STORE: usize = 1;
const BUILD: usize = 2;

/// Turns the steps into tasks. A step waits for the steps before it that
/// provide what it needs, and for any that provide the same path.
fn schedule<'a>(plan: &'a Plan, sandbox: &Sandbox) -> (Vec<Task>, Vec<Work<'a>>) {
    let (mut jobs, mut work) = (Vec::new(), Vec::new());
    let mut providers: HashMap<&StorePath, Vec<usize>> = HashMap::new();
    for step in &plan.steps {
        let (needs, provides, kind, what): (Vec<&StorePath>, Vec<&StorePath>, _, _) = match step {
            Step::Substitute(p) => {
                jobs.push(Task { after: Vec::new(), kind: DOWNLOAD });
                work.push(Work::Download(p));
                (p.info.references.iter().collect(), vec![&p.info.store_path], STORE, Work::Install(p))
            }
            Step::Add(path, content) => {
                (content.references().iter().collect(), vec![path], STORE, Work::Add(path, content))
            }
            Step::Import(i) => (i.references.iter().collect(), vec![&i.store_path], STORE, Work::Import(i)),
            Step::Build(b) => {
                let shell = sandbox.shell.iter().filter_map(|(p, _)| providers.get_key_value(p));
                let needs = b.needs.iter().chain(shell.map(|(p, _)| *p)).collect();
                (needs, b.outputs.values().collect(), BUILD, Work::Build(b))
            }
        };
        let mut after: BTreeSet<usize> =
            needs.iter().chain(&provides).filter_map(|p| providers.get(p)).flatten().copied().collect();
        if let Work::Install(_) = what {
            after.insert(jobs.len() - 1);
        }
        provides.into_iter().for_each(|p| providers.entry(p).or_default().push(jobs.len()));
        jobs.push(Task { after: after.into_iter().collect(), kind });
        work.push(what);
    }
    (jobs, work)
}

/// Carries out `plan`: downloads in parallel, up to `max_builds` builds at a
/// time, and everything as soon as what it needs is valid.
pub fn apply(
    cache: &BinaryCache,
    store: &StoreRoot,
    sandbox: &Sandbox,
    plan: &Plan,
    max_builds: usize,
    on_event: impl FnMut(Event<'_>) + Send,
) -> Result<(), BuildError> {
    store.prepare()?;
    let (jobs, work) = schedule(plan, sandbox);
    let on_event = Mutex::new(on_event);
    let emit = |e: Event| (on_event.lock().expect("event callback panicked"))(e);
    let fetch_event = |e: substitute::Event| match e {
        substitute::Event::Fetching { path, file_size } => emit(Event::Fetching { path, file_size }),
        substitute::Event::Valid { path, nar_size } => emit(Event::Valid { path, nar_size }),
    };
    let limits = [substitute::PARALLEL_DOWNLOADS, 1, max_builds.max(1)];
    // When something fails, other builds are stopped, as Nix does.
    let builders = Group::default();
    let work = |t: usize| match work[t] {
        Work::Download(p) => Ok(substitute::download(cache, store, p, fetch_event)?),
        Work::Install(p) => Ok(substitute::install(store, p, fetch_event)?),
        Work::Add(path, content) => {
            if store.is_valid(path) {
                return Ok(());
            }
            let dest = store.real_path(path);
            nar::remove_tree(&dest)?;
            let info = content.write(path, &dest)?;
            store.register(&info)?;
            emit(Event::Valid { path, nar_size: info.nar_size });
            Ok(())
        }
        Work::Import(info) => {
            let path = &info.store_path;
            if store.is_valid(path) {
                return Ok(());
            }
            emit(Event::Importing { path });
            let dest = store.real_path(path);
            nar::remove_tree(&dest)?;
            host::copy_path(info, &dest)?;
            store.register(info)?;
            emit(Event::Valid { path, nar_size: info.nar_size });
            Ok(())
        }
        Work::Build(b) => {
            if b.outputs.values().all(|o| store.is_valid(o)) {
                return Ok(());
            }
            emit(Event::Building { drv: &b.drv_path });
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
                builders: &builders,
            };
            let drv = &b.drv_path;
            let infos = sandbox::build(store, sandbox, &job, |line| emit(Event::Log { drv, line }))?;
            for i in &infos {
                emit(Event::Valid { path: &i.store_path, nar_size: i.nar_size });
            }
            Ok(())
        }
    };
    let result = tasks::run(&jobs, &limits, work, || builders.kill());
    if result.is_err() {
        plan.substitutions().try_for_each(|p| substitute::discard(store, p))?;
    }
    result
}
