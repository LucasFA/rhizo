//! Read-only access to derivations in the local store, and checks that our
//! computations agree with the paths Nix recorded.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;

use crate::derivation::{Derivation, DrvError, DrvHasher};
use crate::store_path::StorePath;

/// Reads and parses the `.drv` file at `path`.
pub fn read_drv(path: &str) -> Result<Derivation, DrvError> {
    let bytes = fs::read(path).map_err(|e| DrvError::Load { path: path.into(), reason: e.to_string() })?;
    Derivation::parse(&bytes).map_err(|e| match e {
        DrvError::Parse { offset, expected } => {
            DrvError::Load { path: path.into(), reason: format!("byte {offset}: expected {expected}") }
        }
        e => e,
    })
}

/// The result of checking one `.drv` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrvCheck {
    pub drv_path: String,
    /// Our ATerm printer reproduced the file byte for byte.
    pub roundtrip: bool,
    /// The `.drv` path we compute from the contents.
    pub computed_drv_path: String,
    /// Per output: the path recorded in the file and the one we compute.
    pub outputs: BTreeMap<String, (String, String)>,
}

impl DrvCheck {
    pub fn ok(&self) -> bool {
        self.roundtrip
            && self.computed_drv_path == self.drv_path
            && self.outputs.values().all(|(want, got)| want == got)
    }
}

/// Checks derivations against what Nix wrote, sharing the hash cache
/// across calls.
type Loader = fn(&str) -> Result<Derivation, DrvError>;

pub struct Checker {
    hasher: DrvHasher<Loader>,
}

impl Default for Checker {
    fn default() -> Self {
        Self { hasher: DrvHasher::new(read_drv) }
    }
}

impl Checker {
    pub fn check(&mut self, drv_path: &str) -> Result<DrvCheck, DrvError> {
        let bytes = fs::read(drv_path)
            .map_err(|e| DrvError::Load { path: drv_path.into(), reason: e.to_string() })?;
        let drv = Derivation::parse(&bytes)?;
        let sp = StorePath::parse(drv_path)?;
        let name = sp
            .drv_name()
            .ok_or_else(|| DrvError::Load { path: drv_path.into(), reason: "not a .drv path".into() })?;
        let roundtrip = drv.to_aterm().as_bytes() == bytes.as_slice();
        let computed_drv_path = drv.drv_path(name)?.to_string();
        let computed = self.hasher.output_paths(&drv, name)?;
        let outputs = drv
            .outputs
            .iter()
            .map(|(o, out)| {
                let got = computed.get(o).map(ToString::to_string).unwrap_or_default();
                (o.clone(), (out.path.clone(), got))
            })
            .collect();
        Ok(DrvCheck { drv_path: drv_path.into(), roundtrip, computed_drv_path, outputs })
    }

    /// Checks `root` and every derivation it depends on, in breadth-first
    /// order. Each entry is the path and its result.
    pub fn check_closure(&mut self, root: &str) -> Vec<(String, Result<DrvCheck, DrvError>)> {
        let mut seen = BTreeSet::from([root.to_owned()]);
        let mut queue = VecDeque::from([root.to_owned()]);
        let mut results = Vec::new();
        while let Some(p) = queue.pop_front() {
            if let Ok(drv) = read_drv(&p) {
                for input in drv.input_drvs.keys() {
                    if seen.insert(input.clone()) {
                        queue.push_back(input.clone());
                    }
                }
            }
            let r = self.check(&p);
            results.push((p, r));
        }
        results
    }
}
