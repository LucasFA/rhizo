//! Realising derivations into a store root: plan what to substitute,
//! import and build, then do it, building in a bubblewrap sandbox.
//!
//! What rhizo's own evaluator can't do yet is left to the host's Nix
//! ([`host`]).

pub mod add;
pub mod attrs_sh;
pub mod checkout;
pub mod clean;
pub mod develop;
mod export_graph;
pub mod files;
mod git;
pub mod host;
pub mod import;
pub mod index;
pub mod installable;
pub mod kill;
pub mod profile;
pub mod query;
pub mod realise;
pub mod resolve;
pub mod run;
pub mod sandbox;
pub mod sbom;
pub mod scan;
pub mod source;
mod tokens;

use std::fmt;
use std::io;
use std::path::PathBuf;

use rhizo_cache::CacheError;
use rhizo_core::DrvError;

#[derive(Debug)]
pub enum BuildError {
    Usage(String),
    /// The host's Nix failed or answered unexpectedly.
    Host(String),
    /// The output-path index was asked, but has not been built.
    NoIndex(String),
    Cache(CacheError),
    Drv(DrvError),
    Io(io::Error),
    Unsupported(String),
    /// A package has no program of the name that it should have.
    NoProgram(String),
    /// About what is installed.
    Profile {
        code: &'static str,
        message: String,
    },
    /// From rhizo's own evaluator, which has its own codes.
    Eval {
        code: &'static str,
        message: String,
    },
    BuildFailed {
        drv: String,
        status: String,
        log: PathBuf,
        tail: String,
    },
    Output {
        drv: String,
        reason: String,
    },
}

impl BuildError {
    /// A stable code for machine consumers.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Usage(_) => "build.usage",
            Self::Host(_) => "build.host",
            Self::NoIndex(_) => "index.missing",
            Self::Cache(e) => e.code(),
            Self::Drv(e) => e.code(),
            Self::Io(_) => "build.io",
            Self::Unsupported(_) => "build.unsupported",
            Self::NoProgram(_) => "run.no-program",
            Self::Profile { code, .. } | Self::Eval { code, .. } => code,
            Self::BuildFailed { .. } => "build.failed",
            Self::Output { .. } => "build.output",
        }
    }
}

impl fmt::Display for BuildError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usage(m)
            | Self::Host(m)
            | Self::NoProgram(m)
            | Self::Profile { message: m, .. }
            | Self::Eval { message: m, .. } => f.write_str(m),
            Self::NoIndex(what) => write!(f, "there is no index of {what} yet; build it with `rhizo index`"),
            Self::Cache(e) => e.fmt(f),
            Self::Drv(e) => e.fmt(f),
            Self::Io(e) => e.fmt(f),
            Self::Unsupported(m) => write!(f, "unsupported: {m}"),
            Self::BuildFailed { drv, status, log, tail } => {
                write!(f, "builder for {drv} failed ({status}); log: {}\n{tail}", log.display())
            }
            Self::Output { drv, reason } => write!(f, "{drv}: {reason}"),
        }
    }
}

impl std::error::Error for BuildError {}

/// A directory of rhizo's own: `$XDG_CACHE_HOME/rhizo/<name>` or
/// `~/.cache/rhizo/<name>`.
fn cache_dir(name: &str) -> Result<PathBuf, BuildError> {
    own_dir("XDG_CACHE_HOME", ".cache", name)
}

/// The same for other kinds of directories: `variable` has the place for
/// them, which is `default` in the home directory if it isn't set.
fn own_dir(variable: &str, default: &str, name: &str) -> Result<PathBuf, BuildError> {
    let var = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    var(variable)
        .filter(|p| p.is_absolute())
        .or_else(|| Some(var("HOME")?.join(default)))
        .map(|c| c.join("rhizo").join(name))
        .ok_or_else(|| BuildError::Usage(format!("neither {variable} nor HOME is set")))
}

impl From<io::Error> for BuildError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<CacheError> for BuildError {
    fn from(e: CacheError) -> Self {
        Self::Cache(e)
    }
}

impl From<DrvError> for BuildError {
    fn from(e: DrvError) -> Self {
        Self::Drv(e)
    }
}
