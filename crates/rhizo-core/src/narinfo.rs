//! `.narinfo` files: a binary cache's description of one store path.
//!
//! ```text
//! StorePath: /nix/store/s8pg…-hello-2.12.3
//! URL: nar/1kwx….nar.zst          where the (compressed) NAR is, relative to the cache
//! Compression: zstd
//! FileHash: sha256:1984…          hash and size of the compressed file
//! FileSize: 64920
//! NarHash: sha256:1kwx…           hash and size of the NAR itself
//! NarSize: 279592
//! References: fnbh…-glibc-2.44-79 s8pg…-hello-2.12.3
//! Deriver: h3xw…-hello-2.12.3.drv
//! Sig: cache.nixos.org-1:poBk…==
//! ```
//!
//! Signatures cover only the [fingerprint](NarInfo::fingerprint): store
//! path, NAR hash, NAR size and references. The URL, compression and file
//! hash are unsigned, so whatever is downloaded must be checked against the
//! NAR hash after decompression. `Deriver` is unsigned too, and the `.drv`
//! it names may exist nowhere: don't rely on it.

use std::fmt;

use crate::hash::Sha256Hash;
use crate::nixbase32;
use crate::store_path::{StorePath, StorePathError};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NarInfo {
    pub store_path: StorePath,
    pub url: String,
    pub compression: String,
    pub file_hash: Option<String>,
    pub file_size: Option<u64>,
    pub nar_hash: Sha256Hash,
    pub nar_size: u64,
    pub references: Vec<StorePath>,
    pub deriver: Option<String>,
    pub sigs: Vec<String>,
    pub ca: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NarInfoError {
    Syntax { line: usize, reason: String },
    Missing(&'static str),
    StorePath(StorePathError),
}

impl NarInfoError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Syntax { .. } => "narinfo.syntax",
            Self::Missing(_) => "narinfo.missing-field",
            Self::StorePath(_) => "narinfo.store-path",
        }
    }
}

impl fmt::Display for NarInfoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Syntax { line, reason } => write!(f, "narinfo line {line}: {reason}"),
            Self::Missing(field) => write!(f, "narinfo has no {field} field"),
            Self::StorePath(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for NarInfoError {}

impl From<StorePathError> for NarInfoError {
    fn from(e: StorePathError) -> Self {
        Self::StorePath(e)
    }
}

/// Parses `sha256:<nix32>` (the form narinfo files use) into a digest.
pub fn parse_sha256(s: &str) -> Option<Sha256Hash> {
    let h = s.strip_prefix("sha256:")?;
    nixbase32::decode(h)?.try_into().ok()
}

impl NarInfo {
    pub fn parse(text: &str) -> Result<Self, NarInfoError> {
        let mut store_path = None;
        let (mut url, mut compression, mut nar_hash, mut nar_size) = (None, None, None, None);
        let (mut file_hash, mut file_size, mut deriver, mut ca) = (None, None, None, None);
        let (mut references, mut sigs) = (Vec::new(), Vec::new());
        for (i, line) in text.lines().enumerate() {
            let line_no = i + 1;
            let syntax = |reason: &str| NarInfoError::Syntax { line: line_no, reason: reason.to_owned() };
            if line.is_empty() {
                continue;
            }
            let (key, value) = line.split_once(": ").ok_or_else(|| syntax("expected \"Key: value\""))?;
            let num = |v: &str| v.parse::<u64>().map_err(|_| syntax("expected a number"));
            match key {
                "StorePath" => store_path = Some(StorePath::parse(value)?),
                "URL" => url = Some(value.to_owned()),
                "Compression" => compression = Some(value.to_owned()),
                "FileHash" => file_hash = Some(value.to_owned()),
                "FileSize" => file_size = Some(num(value)?),
                "NarHash" => {
                    nar_hash = Some(parse_sha256(value).ok_or_else(|| syntax("expected sha256:<nix32>"))?)
                }
                "NarSize" => nar_size = Some(num(value)?),
                "References" => {
                    references = value
                        .split(' ')
                        .filter(|r| !r.is_empty())
                        .map(StorePath::from_base_name)
                        .collect::<Result<_, _>>()?;
                }
                "Deriver" if value != "unknown-deriver" => deriver = Some(value.to_owned()),
                "Sig" => sigs.push(value.to_owned()),
                "CA" => ca = Some(value.to_owned()),
                _ => {} // Unknown keys are ignored, as Nix does.
            }
        }
        references.sort();
        references.dedup();
        Ok(Self {
            store_path: store_path.ok_or(NarInfoError::Missing("StorePath"))?,
            url: url.ok_or(NarInfoError::Missing("URL"))?,
            // Nix assumes bzip2 when this is absent (the format's oldest default).
            compression: compression.unwrap_or_else(|| "bzip2".to_owned()),
            file_hash,
            file_size,
            nar_hash: nar_hash.ok_or(NarInfoError::Missing("NarHash"))?,
            nar_size: nar_size.ok_or(NarInfoError::Missing("NarSize"))?,
            references,
            deriver,
            sigs,
            ca,
        })
    }

    /// The narinfo text form. `parse(to_text())` gives back the same value.
    pub fn to_text(&self) -> String {
        let mut s =
            format!("StorePath: {}\nURL: {}\nCompression: {}\n", self.store_path, self.url, self.compression);
        if let Some(h) = &self.file_hash {
            s += &format!("FileHash: {h}\n");
        }
        if let Some(n) = self.file_size {
            s += &format!("FileSize: {n}\n");
        }
        s += &format!("NarHash: sha256:{}\nNarSize: {}\n", nixbase32::encode(&self.nar_hash), self.nar_size);
        let refs: Vec<String> = self.references.iter().map(StorePath::base_name).collect();
        s += &format!("References: {}\n", refs.join(" "));
        if let Some(d) = &self.deriver {
            s += &format!("Deriver: {d}\n");
        }
        for sig in &self.sigs {
            s += &format!("Sig: {sig}\n");
        }
        if let Some(ca) = &self.ca {
            s += &format!("CA: {ca}\n");
        }
        s
    }

    /// The string a signature signs: `1;<path>;sha256:<nix32>;<size>;<refs>`,
    /// with references as full paths, sorted, separated by commas.
    pub fn fingerprint(&self) -> String {
        let refs: Vec<String> = self.references.iter().map(ToString::to_string).collect();
        format!(
            "1;{};sha256:{};{};{}",
            self.store_path,
            nixbase32::encode(&self.nar_hash),
            self.nar_size,
            refs.join(",")
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HELLO: &str = "\
StorePath: /nix/store/s8pga4pj15p7yhx2ksgcy12rif9xqbrc-hello-2.12.3
URL: nar/1kwxq00ck0jzwavwq4zm0p4zj725csbr7a4h7c5vz1myw5vr67fs.nar.zst
Compression: zstd
FileHash: sha256:1984jm6a0iz1yhbn60baj61318j2kz97pszy023aslmhirjra1i3
FileSize: 64920
NarHash: sha256:1kwxq00ck0jzwavwq4zm0p4zj725csbr7a4h7c5vz1myw5vr67fs
NarSize: 279592
References: fnbham638axrrfpkmkhrmkhs50d76cyh-glibc-2.44-79 s8pga4pj15p7yhx2ksgcy12rif9xqbrc-hello-2.12.3
Deriver: h3xwlj5r8xj3dpx5r7fhv6gx7bikrc99-hello-2.12.3.drv
Sig: cache.nixos.org-1:poBkYlBuY9VKbTiwDOcXsfgDBWijzTFL0TXBxLi2MSLoAAbCOAtAoawD/kIs1EVA7wENBwfFnP1EXxP+I/N9Bw==
";

    #[test]
    fn parses_cache_nixos_org_entry() {
        let n = NarInfo::parse(HELLO).unwrap();
        assert_eq!(n.store_path.name(), "hello-2.12.3");
        assert_eq!(n.compression, "zstd");
        assert_eq!(n.nar_size, 279592);
        assert_eq!(n.references.len(), 2);
        assert_eq!(n.sigs.len(), 1);
        assert_eq!(n.to_text(), HELLO);
        assert_eq!(
            n.fingerprint(),
            "1;/nix/store/s8pga4pj15p7yhx2ksgcy12rif9xqbrc-hello-2.12.3;\
             sha256:1kwxq00ck0jzwavwq4zm0p4zj725csbr7a4h7c5vz1myw5vr67fs;279592;\
             /nix/store/fnbham638axrrfpkmkhrmkhs50d76cyh-glibc-2.44-79,\
             /nix/store/s8pga4pj15p7yhx2ksgcy12rif9xqbrc-hello-2.12.3"
        );
    }

    #[test]
    fn reports_missing_and_bad_fields() {
        let e =
            NarInfo::parse(&format!("URL: x\nNarHash: sha256:{}\nNarSize: 1\n", "0".repeat(52))).unwrap_err();
        assert_eq!(e, NarInfoError::Missing("StorePath"));
        let e = NarInfo::parse(&HELLO.replace("NarSize: 279592", "NarSize: lots")).unwrap_err();
        assert!(matches!(e, NarInfoError::Syntax { line: 7, .. }), "{e:?}");
    }
}
