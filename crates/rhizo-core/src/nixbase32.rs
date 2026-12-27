//! Nix's base-32 encoding.
//!
//! This is not RFC 4648. The alphabet omits `e`, `o`, `u` and `t`, and the
//! byte order is reversed: the last character encodes the lowest bits of the
//! first byte.

const ALPHABET: &[u8; 32] = b"0123456789abcdfghijklmnpqrsvwxyz";

/// The length of the encoding of `len` bytes.
pub const fn encoded_len(len: usize) -> usize {
    if len == 0 { 0 } else { (len * 8 - 1) / 5 + 1 }
}

/// The number of bytes that `len` characters decode to.
pub const fn decoded_len(len: usize) -> usize {
    len * 5 / 8
}

pub fn encode(bytes: &[u8]) -> String {
    let len = encoded_len(bytes.len());
    let mut out = String::with_capacity(len);
    for n in (0..len).rev() {
        let b = n * 5;
        let (i, j) = (b / 8, b % 8);
        let lo = u16::from(bytes[i]) >> j;
        let hi = bytes.get(i + 1).map_or(0, |&x| u16::from(x) << (8 - j));
        out.push(ALPHABET[((lo | hi) & 0x1f) as usize] as char);
    }
    out
}

/// Decodes `s`. Returns `None` on an invalid character, or when the input
/// has set bits beyond the decoded length (a non-canonical encoding).
pub fn decode(s: &str) -> Option<Vec<u8>> {
    let s = s.as_bytes();
    let mut out = vec![0u8; decoded_len(s.len())];
    for (n, &c) in s.iter().rev().enumerate() {
        let digit = ALPHABET.iter().position(|&a| a == c)? as u16;
        let b = n * 5;
        let (i, j) = (b / 8, b % 8);
        let v = digit << j;
        if i < out.len() {
            out[i] |= v as u8;
        } else if v != 0 {
            return None;
        }
        let carry = (v >> 8) as u8;
        if i + 1 < out.len() {
            out[i + 1] |= carry;
        } else if carry != 0 {
            return None;
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lengths() {
        assert_eq!(encoded_len(20), 32);
        assert_eq!(encoded_len(32), 52);
        assert_eq!(decoded_len(32), 20);
        assert_eq!(decoded_len(52), 32);
    }

    #[test]
    fn known_vector() {
        // sha256("") in Nix's base 32, as printed by `nix hash file --base32 /dev/null`.
        let empty = crate::hash::sha256(b"");
        assert_eq!(encode(&empty), "0mdqa9w1p6cmli6976v4wi0sw9r4p5prkj7lzfd1877wk11c9c73");
    }

    #[test]
    fn roundtrip() {
        for len in [0usize, 1, 5, 19, 20, 32, 64] {
            let bytes: Vec<u8> = (0..len).map(|i| (i * 37 + 11) as u8).collect();
            let enc = encode(&bytes);
            assert_eq!(enc.len(), encoded_len(len));
            assert_eq!(decode(&enc).unwrap(), bytes, "len {len}");
        }
    }

    #[test]
    fn rejects_bad_input() {
        assert_eq!(decode("e"), None);
        // 52 characters carry 260 bits for 256: a top digit above 1 sets
        // bits past the end.
        assert_eq!(decode(&format!("2{}", "0".repeat(51))), None);
        assert!(decode(&format!("1{}", "0".repeat(51))).is_some());
    }
}
