//! Hash helpers: SHA-256, hex, and Nix's XOR hash compression.

use sha2::{Digest, Sha256};

pub type Sha256Hash = [u8; 32];

pub fn sha256(data: impl AsRef<[u8]>) -> Sha256Hash {
    Sha256::digest(data.as_ref()).into()
}

pub fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push(DIGITS[(b >> 4) as usize] as char);
        s.push(DIGITS[(b & 0xf) as usize] as char);
    }
    s
}

pub fn from_hex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok()).collect()
}

/// Folds a hash to `N` bytes by XOR, as Nix does for store-path digests.
pub fn compress<const N: usize>(hash: &[u8]) -> [u8; N] {
    let mut out = [0u8; N];
    for (i, &b) in hash.iter().enumerate() {
        out[i % N] ^= b;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_roundtrip() {
        let h = sha256(b"abc");
        assert_eq!(hex(&h), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert_eq!(from_hex(&hex(&h)).unwrap(), h);
        assert_eq!(from_hex("abc"), None);
        assert_eq!(from_hex("zz"), None);
    }

    #[test]
    fn compress_xors() {
        let out: [u8; 2] = compress(&[1, 2, 4, 8, 16]);
        assert_eq!(out, [1 ^ 4 ^ 16, 2 ^ 8]);
    }
}
