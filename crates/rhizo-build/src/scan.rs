//! Finding the store paths a build output refers to.
//!
//! Like Nix, we look for the 32-character hash part of every *candidate*
//! path (the build's input closure and its own outputs) anywhere in the
//! output's NAR serialization: file contents, symlink targets and names. A
//! hash part that appears means a reference.

use std::collections::{BTreeSet, HashMap};
use std::io::{self, Write};

use rhizo_core::StorePath;
use rhizo_core::hash::Sha256Hash;
use sha2::{Digest, Sha256};

const HASH_LEN: usize = 32;

fn is_nix32(c: u8) -> bool {
    matches!(c, b'0'..=b'9' | b'a'..=b'd' | b'f'..=b'n' | b'p'..=b's' | b'v'..=b'z')
}

/// A writer that hashes, counts and scans everything written to it.
pub struct RefScanner {
    hasher: Sha256,
    len: u64,
    candidates: HashMap<[u8; HASH_LEN], StorePath>,
    found: BTreeSet<StorePath>,
    /// The last `HASH_LEN - 1` bytes seen, so hashes split across writes
    /// are still found.
    carry: Vec<u8>,
}

impl RefScanner {
    pub fn new<'a>(candidates: impl IntoIterator<Item = &'a StorePath>) -> Self {
        let candidates = candidates
            .into_iter()
            .map(|p| {
                let h: [u8; HASH_LEN] = p.base_name().as_bytes()[..HASH_LEN].try_into().expect("hash part");
                (h, p.clone())
            })
            .collect();
        Self { hasher: Sha256::new(), len: 0, candidates, found: BTreeSet::new(), carry: Vec::new() }
    }

    fn scan(&mut self, data: &[u8]) {
        let mut run = 0usize;
        for (i, &c) in data.iter().enumerate() {
            run = if is_nix32(c) { run + 1 } else { 0 };
            if run >= HASH_LEN {
                let window: &[u8; HASH_LEN] = data[i + 1 - HASH_LEN..=i].try_into().expect("window");
                if let Some(p) = self.candidates.get(window) {
                    self.found.insert(p.clone());
                }
            }
        }
    }

    /// The NAR hash, NAR size and references found.
    pub fn finish(self) -> (Sha256Hash, u64, BTreeSet<StorePath>) {
        (self.hasher.finalize().into(), self.len, self.found)
    }
}

impl Write for RefScanner {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.hasher.update(buf);
        self.len += buf.len() as u64;
        let mut data = std::mem::take(&mut self.carry);
        data.extend_from_slice(buf);
        self.scan(&data);
        let keep = data.len().min(HASH_LEN - 1);
        self.carry = data[data.len() - keep..].to_vec();
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_hashes_across_write_boundaries() {
        let a = StorePath::parse("/nix/store/fnbham638axrrfpkmkhrmkhs50d76cyh-glibc-2.44-79").unwrap();
        let b = StorePath::parse("/nix/store/s8pga4pj15p7yhx2ksgcy12rif9xqbrc-hello-2.12.3").unwrap();
        let c = StorePath::parse("/nix/store/5yk9i4x442q0gi3xhjwlkmzq30m8dxmr-xgcc-16.2.0-libgcc").unwrap();
        let mut s = RefScanner::new([&a, &b, &c]);
        let text = format!("RUNPATH={a}/lib:x\0 and #!{b}/bin/sh");
        // Byte by byte: every hash straddles writes.
        for byte in text.as_bytes() {
            s.write_all(&[*byte]).unwrap();
        }
        let (h, n, found) = s.finish();
        assert_eq!(found, BTreeSet::from([a, b]));
        assert_eq!(n, text.len() as u64);
        assert_eq!(h, rhizo_core::hash::sha256(text.as_bytes()));
    }

    #[test]
    fn ignores_partial_matches() {
        let a = StorePath::parse("/nix/store/fnbham638axrrfpkmkhrmkhs50d76cyh-glibc-2.44-79").unwrap();
        let mut s = RefScanner::new([&a]);
        // Only 31 characters of the hash.
        s.write_all(b"/nix/store/fnbham638axrrfpkmkhrmkhs50d76cy-x").unwrap();
        assert!(s.finish().2.is_empty());
    }
}
