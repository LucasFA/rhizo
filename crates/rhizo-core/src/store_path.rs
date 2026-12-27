//! Store paths and the ways Nix computes them.
//!
//! A store path is `<store dir>/<digest>-<name>`. The digest is the first 160
//! bits of a SHA-256 fingerprint, XOR-folded and written in Nix base 32. The
//! fingerprint is `<type>:sha256:<hex hash>:<store dir>:<name>`, where `type`
//! says what the path holds:
//!
//! | type                 | used for                                        |
//! |----------------------|-------------------------------------------------|
//! | `text[:ref]*`        | `.drv` files and `builtins.toFile`              |
//! | `source[:ref]*`      | added sources; recursive SHA-256 fixed outputs  |
//! | `output:<name>`      | outputs of input-addressed derivations          |
//! | `output:out`         | other fixed outputs (hash of a `fixed:out:` string) |

use std::fmt;

use crate::hash::{self, Sha256Hash};
use crate::nixbase32;

pub const STORE_DIR: &str = "/nix/store";
pub const DIGEST_LEN: usize = 20;
const DIGEST_CHARS: usize = nixbase32::encoded_len(DIGEST_LEN);
pub const MAX_NAME_LEN: usize = 211;

#[derive(Clone, PartialEq, Eq, Hash)]
pub struct StorePath {
    digest: [u8; DIGEST_LEN],
    name: String,
}

/// Store paths sort by their printed form, as in Nix. Because Nix base 32 is
/// written in reverse byte order, this differs from sorting by digest bytes.
impl Ord for StorePath {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.base_name().cmp(&other.base_name())
    }
}

impl PartialOrd for StorePath {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StorePathError {
    NotInStore(String),
    BadDigest(String),
    BadName(String),
}

impl fmt::Display for StorePathError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotInStore(p) => write!(f, "not a path in {STORE_DIR}: {p:?}"),
            Self::BadDigest(p) => write!(f, "invalid store path digest: {p:?}"),
            Self::BadName(n) => write!(f, "invalid store path name: {n:?}"),
        }
    }
}

impl std::error::Error for StorePathError {}

/// Checks a store path name: 1 to 211 characters from `[A-Za-z0-9+-._?=]`,
/// not starting with `.`.
pub fn validate_name(name: &str) -> Result<(), StorePathError> {
    let ok = !name.is_empty()
        && name.len() <= MAX_NAME_LEN
        && !name.starts_with('.')
        && name.bytes().all(|c| c.is_ascii_alphanumeric() || b"+-._?=".contains(&c));
    if ok { Ok(()) } else { Err(StorePathError::BadName(name.to_owned())) }
}

impl StorePath {
    pub fn from_parts(digest: [u8; DIGEST_LEN], name: &str) -> Result<Self, StorePathError> {
        validate_name(name)?;
        Ok(Self { digest, name: name.to_owned() })
    }

    /// Parses `<digest>-<name>`, the last component of a store path.
    pub fn from_base_name(base: &str) -> Result<Self, StorePathError> {
        let bad = || StorePathError::BadDigest(base.to_owned());
        let (d, rest) = base.split_at_checked(DIGEST_CHARS).ok_or_else(bad)?;
        let name = rest.strip_prefix('-').ok_or_else(bad)?;
        let digest = nixbase32::decode(d).ok_or_else(bad)?;
        Self::from_parts(digest.try_into().map_err(|_| bad())?, name)
    }

    /// Parses an absolute store path such as `/nix/store/<digest>-hello-2.12`.
    pub fn parse(path: &str) -> Result<Self, StorePathError> {
        let base = path
            .strip_prefix(STORE_DIR)
            .and_then(|p| p.strip_prefix('/'))
            .filter(|b| !b.contains('/'))
            .ok_or_else(|| StorePathError::NotInStore(path.to_owned()))?;
        Self::from_base_name(base)
    }

    pub fn digest(&self) -> &[u8; DIGEST_LEN] {
        &self.digest
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn base_name(&self) -> String {
        format!("{}-{}", nixbase32::encode(&self.digest), self.name)
    }

    /// The derivation name of a `.drv` path (its name without `.drv`).
    pub fn drv_name(&self) -> Option<&str> {
        self.name.strip_suffix(".drv")
    }
}

impl fmt::Display for StorePath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{STORE_DIR}/{}", self.base_name())
    }
}

impl fmt::Debug for StorePath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "StorePath({self})")
    }
}

/// `makeStorePath` in Nix.
pub fn make(ty: &str, hash: &Sha256Hash, name: &str) -> Result<StorePath, StorePathError> {
    let fingerprint = format!("{ty}:sha256:{}:{STORE_DIR}:{name}", hash::hex(hash));
    StorePath::from_parts(hash::compress(&hash::sha256(fingerprint)), name)
}

fn type_with_refs<'a>(base: &str, refs: impl IntoIterator<Item = &'a StorePath>) -> String {
    let mut refs: Vec<_> = refs.into_iter().collect();
    refs.sort();
    refs.dedup();
    let mut ty = base.to_owned();
    for r in refs {
        ty.push(':');
        ty.push_str(&r.to_string());
    }
    ty
}

/// The path of a text file with these contents and references, such as a
/// `.drv` file (`makeTextPath`).
pub fn make_text<'a>(
    name: &str,
    contents_hash: &Sha256Hash,
    refs: impl IntoIterator<Item = &'a StorePath>,
) -> Result<StorePath, StorePathError> {
    make(&type_with_refs("text", refs), contents_hash, name)
}

/// The path of an added source tree whose NAR serialization has this hash.
pub fn make_source<'a>(
    name: &str,
    nar_hash: &Sha256Hash,
    refs: impl IntoIterator<Item = &'a StorePath>,
) -> Result<StorePath, StorePathError> {
    make(&type_with_refs("source", refs), nar_hash, name)
}

/// How a fixed output's contents are hashed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IngestionMethod {
    /// The file's bytes (`outputHashMode = "flat"`).
    Flat,
    /// The NAR serialization (`"recursive"`, written `r:` in `.drv` files).
    Recursive,
    /// Text with references (`text:`), as for `.drv` files.
    Text,
}

/// The path of a fixed output (`makeFixedOutputPath`). `hash_algo` is the
/// algorithm name, such as `sha256`, and `hash` the raw digest.
pub fn make_fixed_output(
    name: &str,
    method: IngestionMethod,
    hash_algo: &str,
    hash: &[u8],
) -> Result<StorePath, StorePathError> {
    match method {
        IngestionMethod::Recursive if hash_algo == "sha256" => {
            let h: Sha256Hash = hash.try_into().map_err(|_| StorePathError::BadName(name.into()))?;
            make_source(name, &h, [])
        }
        IngestionMethod::Text => {
            let h: Sha256Hash = hash.try_into().map_err(|_| StorePathError::BadName(name.into()))?;
            make_text(name, &h, [])
        }
        IngestionMethod::Flat | IngestionMethod::Recursive => {
            let prefix = if method == IngestionMethod::Recursive { "r:" } else { "" };
            let inner = format!("fixed:out:{prefix}{hash_algo}:{}:", hash::hex(hash));
            make("output:out", &hash::sha256(inner), name)
        }
    }
}

/// The name of a derivation's output path: `name` for `out`, otherwise
/// `name-output`.
pub fn output_path_name(drv_name: &str, output: &str) -> String {
    if output == "out" { drv_name.to_owned() } else { format!("{drv_name}-{output}") }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_display_roundtrip() {
        let s = "/nix/store/7h7rlkx7mp8w7v5ga1vpzizh8knmrxkp-source";
        let p = StorePath::parse(s).unwrap();
        assert_eq!(p.to_string(), s);
        assert_eq!(p.name(), "source");
    }

    #[test]
    fn parse_rejects() {
        for bad in [
            "/nix/store/short-x",
            "/tmp/7h7rlkx7mp8w7v5ga1vpzizh8knmrxkp-source",
            "/nix/store/7h7rlkx7mp8w7v5ga1vpzizh8knmrxkp-.hidden",
            "/nix/store/7h7rlkx7mp8w7v5ga1vpzizh8knmrxkp-a/b",
            "/nix/store/7h7rlkx7mp8w7v5ga1vpzizh8knmrxkp-sp ace",
            "/nix/store/eh7rlkx7mp8w7v5ga1vpzizh8knmrxkp-source",
        ] {
            assert!(StorePath::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn output_names() {
        assert_eq!(output_path_name("hello-2.12", "out"), "hello-2.12");
        assert_eq!(output_path_name("hello-2.12", "dev"), "hello-2.12-dev");
    }
}
