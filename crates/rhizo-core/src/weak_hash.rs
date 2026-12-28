//! SHA-1 and MD5, only for fixed outputs that still declare them and for
//! `builtins.hashString`.
//! Both are broken against deliberate collisions, so nothing else may rely
//! on them; old sources in nixpkgs pin them, and Nix accepts them.

use std::io;

/// Both hashes work on 64-byte blocks, with the same padding except for the
/// byte order of the final length.
pub struct WeakHash {
    algo: Algo,
    state: [u32; 5],
    block: Vec<u8>,
    len: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Algo {
    Sha1,
    Md5,
}

impl WeakHash {
    pub fn sha1() -> Self {
        Self::new(Algo::Sha1)
    }

    pub fn md5() -> Self {
        Self::new(Algo::Md5)
    }

    fn new(algo: Algo) -> Self {
        let state = [0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476, 0xc3d2e1f0];
        Self { algo, state, block: Vec::with_capacity(64), len: 0 }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.len += data.len() as u64;
        while !data.is_empty() {
            let (now, rest) = data.split_at(data.len().min(64 - self.block.len()));
            self.block.extend_from_slice(now);
            data = rest;
            if self.block.len() == 64 {
                match self.algo {
                    Algo::Sha1 => sha1_block(&mut self.state, &self.block),
                    Algo::Md5 => md5_block(&mut self.state, &self.block),
                }
                self.block.clear();
            }
        }
    }

    pub fn finish(mut self) -> Vec<u8> {
        let bits = self.len * 8;
        self.update(&[0x80]);
        while self.block.len() != 56 {
            self.update(&[0]);
        }
        match self.algo {
            Algo::Sha1 => {
                self.update(&bits.to_be_bytes());
                self.state.iter().flat_map(|w| w.to_be_bytes()).collect()
            }
            Algo::Md5 => {
                self.update(&bits.to_le_bytes());
                self.state[..4].iter().flat_map(|w| w.to_le_bytes()).collect()
            }
        }
    }
}

impl io::Write for WeakHash {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.update(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// FIPS 180-4, section 6.1.2.
fn sha1_block(state: &mut [u32; 5], block: &[u8]) {
    let mut w = [0u32; 80];
    for (w, b) in w.iter_mut().zip(block.chunks_exact(4)) {
        *w = u32::from_be_bytes(b.try_into().expect("4 bytes"));
    }
    for i in 16..80 {
        w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
    }
    let [mut a, mut b, mut c, mut d, mut e] = *state;
    for (i, w) in w.iter().enumerate() {
        let (f, k) = match i {
            0..20 => ((b & c) | (!b & d), 0x5a827999),
            20..40 => (b ^ c ^ d, 0x6ed9eba1),
            40..60 => ((b & c) | (b & d) | (c & d), 0x8f1bbcdc),
            _ => (b ^ c ^ d, 0xca62c1d6u32),
        };
        let t = a.rotate_left(5).wrapping_add(f).wrapping_add(e).wrapping_add(k).wrapping_add(*w);
        (a, b, c, d, e) = (t, a, b.rotate_left(30), c, d);
    }
    for (s, v) in state.iter_mut().zip([a, b, c, d, e]) {
        *s = s.wrapping_add(v);
    }
}

/// RFC 1321, section 3.4.
fn md5_block(state: &mut [u32; 5], block: &[u8]) {
    const SHIFT: [[u32; 4]; 4] = [[7, 12, 17, 22], [5, 9, 14, 20], [4, 11, 16, 23], [6, 10, 15, 21]];
    let word = |i: usize| u32::from_le_bytes(block[4 * i..4 * i + 4].try_into().expect("4 bytes"));
    let [mut a, mut b, mut c, mut d, _] = *state;
    for i in 0..64 {
        let (f, g) = match i / 16 {
            0 => ((b & c) | (!b & d), i),
            1 => ((d & b) | (!d & c), (5 * i + 1) % 16),
            2 => (b ^ c ^ d, (3 * i + 5) % 16),
            _ => (c ^ (b | !d), (7 * i) % 16),
        };
        // The constants are defined as floor(2^32 * |sin(i + 1)|).
        let k = (((i + 1) as f64).sin().abs() * 4294967296.0) as u32;
        let t = a.wrapping_add(f).wrapping_add(k).wrapping_add(word(g)).rotate_left(SHIFT[i / 16][i % 4]);
        (a, b, c, d) = (d, b.wrapping_add(t), b, c);
    }
    for (s, v) in state.iter_mut().zip([a, b, c, d]) {
        *s = s.wrapping_add(v);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::hex;
    use std::io::Write as _;

    #[test]
    fn standard_vectors() {
        let run = |mut h: WeakHash, data: &[u8]| {
            // In uneven pieces, to cross block boundaries.
            data.chunks(37).for_each(|c| h.write_all(c).unwrap());
            hex(&h.finish())
        };
        let million = vec![b'a'; 1_000_000];
        for (data, sha1, md5) in [
            (&b""[..], "da39a3ee5e6b4b0d3255bfef95601890afd80709", "d41d8cd98f00b204e9800998ecf8427e"),
            (b"abc", "a9993e364706816aba3e25717850c26c9cd0d89d", "900150983cd24fb0d6963f7d28e17f72"),
            (&million, "34aa973cd4c4daa4f61eeb2bdbad27316534016f", "7707d6ae4e027c70eea2a935c2296f21"),
        ] {
            assert_eq!(run(WeakHash::sha1(), data), sha1);
            assert_eq!(run(WeakHash::md5(), data), md5);
        }
    }
}
