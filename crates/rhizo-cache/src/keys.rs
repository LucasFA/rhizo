//! Signing keys, in Nix's `name:base64` form.

use std::fmt;

use ed25519_dalek::{Signature, VerifyingKey};
use rhizo_core::base64;
use rhizo_core::narinfo::NarInfo;

pub const CACHE_NIXOS_ORG_KEY: &str = "cache.nixos.org-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY=";

#[derive(Clone)]
pub struct PublicKey {
    pub name: String,
    key: VerifyingKey,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyError(pub String);

impl fmt::Display for KeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid public key {:?}", self.0)
    }
}

impl std::error::Error for KeyError {}

impl fmt::Debug for PublicKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PublicKey({}:{})", self.name, base64::encode(self.key.as_bytes()))
    }
}

impl PublicKey {
    pub fn parse(s: &str) -> Result<Self, KeyError> {
        let bad = || KeyError(s.to_owned());
        let (name, b64) = s.split_once(':').ok_or_else(bad)?;
        let bytes: [u8; 32] = base64::decode(b64).ok_or_else(bad)?.try_into().map_err(|_| bad())?;
        let key = VerifyingKey::from_bytes(&bytes).map_err(|_| bad())?;
        Ok(Self { name: name.to_owned(), key })
    }

    /// Checks one `name:base64` signature over `message`.
    pub fn verify(&self, message: &[u8], sig: &str) -> bool {
        let Some((name, b64)) = sig.split_once(':') else { return false };
        if name != self.name {
            return false;
        }
        let Some(bytes) = base64::decode(b64).and_then(|b| <[u8; 64]>::try_from(b).ok()) else {
            return false;
        };
        self.key.verify_strict(message, &Signature::from_bytes(&bytes)).is_ok()
    }
}

/// The names of the trusted keys that signed `info`'s fingerprint.
pub fn trusted_signers<'k>(info: &NarInfo, keys: &'k [PublicKey]) -> Vec<&'k str> {
    let fp = info.fingerprint();
    keys.iter()
        .filter(|k| info.sigs.iter().any(|s| k.verify(fp.as_bytes(), s)))
        .map(|k| k.name.as_str())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const HELLO: &str = "\
StorePath: /nix/store/s8pga4pj15p7yhx2ksgcy12rif9xqbrc-hello-2.12.3
URL: nar/1kwxq00ck0jzwavwq4zm0p4zj725csbr7a4h7c5vz1myw5vr67fs.nar.zst
Compression: zstd
NarHash: sha256:1kwxq00ck0jzwavwq4zm0p4zj725csbr7a4h7c5vz1myw5vr67fs
NarSize: 279592
References: fnbham638axrrfpkmkhrmkhs50d76cyh-glibc-2.44-79 s8pga4pj15p7yhx2ksgcy12rif9xqbrc-hello-2.12.3
Sig: cache.nixos.org-1:poBkYlBuY9VKbTiwDOcXsfgDBWijzTFL0TXBxLi2MSLoAAbCOAtAoawD/kIs1EVA7wENBwfFnP1EXxP+I/N9Bw==
";

    #[test]
    fn verifies_real_cache_signature() {
        let keys = [PublicKey::parse(CACHE_NIXOS_ORG_KEY).unwrap()];
        let info = NarInfo::parse(HELLO).unwrap();
        assert_eq!(trusted_signers(&info, &keys), ["cache.nixos.org-1"]);
    }

    #[test]
    fn rejects_tampering() {
        let keys = [PublicKey::parse(CACHE_NIXOS_ORG_KEY).unwrap()];
        for tampered in [
            HELLO.replace("NarSize: 279592", "NarSize: 279593"),
            HELLO.replace("fnbham638axrrfpkmkhrmkhs50d76cyh-glibc-2.44-79 ", ""),
            HELLO.replace("poBk", "poBl"),
            HELLO.replace("Sig: cache.nixos.org-1:", "Sig: someone-else:"),
        ] {
            let info = NarInfo::parse(&tampered).unwrap();
            assert!(trusted_signers(&info, &keys).is_empty(), "{tampered}");
        }
    }

    #[test]
    fn parses_keys() {
        assert!(PublicKey::parse("no-colon").is_err());
        assert!(PublicKey::parse("k:Zm9v").is_err());
    }
}
