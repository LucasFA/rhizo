//! Decoding gzip (RFC 1952) and the deflate format in it (RFC 1951).
//!
//! Checksums are not looked at: what is downloaded here has a stronger hash.

use std::io::{self, BufRead, BufReader, Read};

const WINDOW: usize = 32 * 1024;

fn bad(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("gzip: {what}"))
}

/// Bits, from the lowest of each byte.
struct Bits<R> {
    from: BufReader<R>,
    held: u64,
    count: u32,
}

impl<R: Read> Bits<R> {
    /// Holds at least 32 bits, unless the input ends.
    fn fill(&mut self) -> io::Result<()> {
        while self.count <= 56 {
            let Some(&byte) = self.from.fill_buf()?.first() else { break };
            self.from.consume(1);
            self.held |= u64::from(byte) << self.count;
            self.count += 8;
        }
        Ok(())
    }

    /// The next `n` bits, at most 32.
    fn take(&mut self, n: u32) -> io::Result<u32> {
        if self.count < n {
            self.fill()?;
        }
        if self.count < n {
            return Err(bad("it is cut short"));
        }
        let bits = self.held & ((1 << n) - 1);
        self.held >>= n;
        self.count -= n;
        Ok(bits as u32)
    }

    fn byte(&mut self) -> io::Result<u8> {
        self.take(8).map(|b| b as u8)
    }
}

/// A Huffman code: for each length how many codes have it, and the symbols
/// in the order of their codes. Short codes are also in a table.
struct Huffman {
    counts: [u16; 16],
    symbols: Vec<u16>,
    /// By the next `FAST` bits: the symbol and its length, or 0.
    fast: Vec<(u16, u8)>,
}

const FAST: u32 = 10;

impl Huffman {
    fn new(lengths: &[u8]) -> io::Result<Huffman> {
        let mut counts = [0u16; 16];
        for &n in lengths {
            counts[usize::from(n)] += 1;
        }
        counts[0] = 0;
        let (mut left, mut starts, mut codes, mut code) = (1i32, [0u16; 16], [0u16; 16], 0u16);
        for n in 1..16 {
            left = 2 * left - i32::from(counts[n]);
            if left < 0 {
                return Err(bad("a code has too many symbols"));
            }
            starts[n] = starts[n - 1] + counts[n - 1];
            code = (code + counts[n - 1]) << 1;
            codes[n] = code;
        }
        let mut symbols = vec![0; lengths.len()];
        let mut fast = vec![(0, 0); 1 << FAST];
        for (symbol, &n) in lengths.iter().enumerate().filter(|(_, n)| **n > 0) {
            let i = usize::from(n);
            symbols[usize::from(starts[i])] = symbol as u16;
            starts[i] += 1;
            if u32::from(n) <= FAST {
                // Codes come highest bit first.
                let first = codes[i].reverse_bits() >> (16 - n);
                for entry in fast.iter_mut().skip(first.into()).step_by(1 << n) {
                    *entry = (symbol as u16, n);
                }
            }
            codes[i] = codes[i].wrapping_add(1);
        }
        Ok(Huffman { counts, symbols, fast })
    }

    fn next<R: Read>(&self, bits: &mut Bits<R>) -> io::Result<u16> {
        if bits.count < 16 {
            bits.fill()?;
        }
        let (symbol, n) = self.fast[(bits.held & ((1 << FAST) - 1)) as usize];
        if n > 0 && u32::from(n) <= bits.count {
            bits.held >>= n;
            bits.count -= u32::from(n);
            return Ok(symbol);
        }
        let (mut code, mut first, mut index) = (0i32, 0i32, 0i32);
        for n in 1..16 {
            code |= bits.take(1)? as i32;
            let count = i32::from(self.counts[n]);
            if code - count < first {
                return Ok(self.symbols[(index + code - first) as usize]);
            }
            index += count;
            first = (first + count) << 1;
            code <<= 1;
        }
        Err(bad("a code that no symbol has"))
    }
}

enum Block {
    /// Between blocks, and whether the last one was the last.
    None(bool),
    /// Bytes as they are.
    Stored(usize),
    Codes(Box<(Huffman, Huffman)>),
}

/// The contents of a gzip file, which may have several parts.
pub struct Gzip<R> {
    bits: Bits<R>,
    block: Block,
    last: bool,
    /// The last bytes that came out, for copies, and how much of it the
    /// reader has had.
    out: Vec<u8>,
    given: usize,
    /// Without what gzip has before and after the deflated data.
    bare: bool,
    started: bool,
    done: bool,
}

const LENGTHS: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131, 163, 195,
    227, 258,
];
const LENGTH_BITS: [u8; 29] =
    [0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0];
const DISTANCES: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537, 2049, 3073,
    4097, 6145, 8193, 12289, 16385, 24577,
];
/// The order in which the lengths of the code for lengths come.
const ORDER: [usize; 19] = [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15];

impl<R: Read> Gzip<R> {
    pub fn new(from: R) -> Gzip<R> {
        Gzip {
            bits: Bits { from: BufReader::with_capacity(64 * 1024, from), held: 0, count: 0 },
            block: Block::None(true),
            last: false,
            out: Vec::with_capacity(4 * WINDOW),
            given: 0,
            bare: false,
            started: false,
            done: false,
        }
    }

    /// For the deflate format alone, as in zip files.
    pub fn only_deflate(from: R) -> Gzip<R> {
        Gzip { bare: true, block: Block::None(false), ..Gzip::new(from) }
    }

    fn header(&mut self) -> io::Result<()> {
        let bits = &mut self.bits;
        if [bits.byte()?, bits.byte()?, bits.byte()?] != [0x1f, 0x8b, 8] {
            return Err(bad("not a gzip file"));
        }
        let flags = bits.byte()?;
        for _ in 0..6 {
            bits.byte()?;
        }
        if flags & 4 != 0 {
            for _ in 0..bits.take(16)? {
                bits.byte()?;
            }
        }
        // The file's name, and a comment.
        for flag in [8, 16] {
            while flags & flag != 0 && bits.byte()? != 0 {}
        }
        if flags & 2 != 0 {
            bits.take(16)?;
        }
        Ok(())
    }

    /// The codes of a block that brings its own.
    fn codes(&mut self) -> io::Result<(Huffman, Huffman)> {
        let bits = &mut self.bits;
        let literals = bits.take(5)? as usize + 257;
        let distances = bits.take(5)? as usize + 1;
        let mut lengths = [0u8; 19];
        for i in 0..bits.take(4)? as usize + 4 {
            lengths[ORDER[i]] = bits.take(3)? as u8;
        }
        let code = Huffman::new(&lengths)?;
        let mut lengths = Vec::with_capacity(320);
        while lengths.len() < literals + distances {
            let (value, times) = match code.next(bits)? {
                16 => {
                    let last = *lengths.last().ok_or_else(|| bad("nothing to repeat"))?;
                    (last, 3 + bits.take(2)?)
                }
                17 => (0, 3 + bits.take(3)?),
                18 => (0, 11 + bits.take(7)?),
                n => (n as u8, 1),
            };
            lengths.extend((0..times).map(|_| value));
        }
        if lengths.len() > literals + distances {
            return Err(bad("too many code lengths"));
        }
        Ok((Huffman::new(&lengths[..literals])?, Huffman::new(&lengths[literals..])?))
    }

    fn start_block(&mut self) -> io::Result<()> {
        self.last = self.bits.take(1)? == 1;
        self.block = match self.bits.take(2)? {
            0 => {
                self.bits.take(self.bits.count % 8)?;
                let (n, check) = (self.bits.take(16)?, self.bits.take(16)?);
                if n != !check & 0xffff {
                    return Err(bad("a wrong length"));
                }
                Block::Stored(n as usize)
            }
            1 => {
                let mut lengths = [8u8; 288];
                lengths[144..256].fill(9);
                lengths[256..280].fill(7);
                Block::Codes(Box::new((Huffman::new(&lengths)?, Huffman::new(&[5; 30])?)))
            }
            2 => Block::Codes(Box::new(self.codes()?)),
            _ => return Err(bad("an unknown kind of block")),
        };
        Ok(())
    }

    /// Decodes some more. Nothing comes out at the end.
    fn more(&mut self) -> io::Result<()> {
        if self.out.len() > 3 * WINDOW {
            self.out.drain(..self.out.len() - WINDOW);
        }
        self.given = self.out.len();
        let enough = self.out.len() + WINDOW;
        while self.out.len() < enough {
            match &mut self.block {
                Block::None(true) if self.done || self.bare => return Ok(()),
                Block::None(true) => {
                    if self.started {
                        self.bits.take(self.bits.count % 8)?;
                        self.bits.take(32)?;
                        self.bits.take(32)?;
                        // As `gzip` does, ignore what else follows.
                        self.bits.fill()?;
                        if self.bits.count < 16 || self.bits.held & 0xffff != 0x8b1f {
                            self.done = true;
                            return Ok(());
                        }
                    }
                    self.header()?;
                    self.started = true;
                    self.block = Block::None(false);
                }
                Block::None(false) => self.start_block()?,
                Block::Stored(0) => self.block = Block::None(self.last),
                Block::Stored(n) => {
                    *n -= 1;
                    self.out.push(self.bits.byte()?);
                }
                Block::Codes(codes) => match codes.0.next(&mut self.bits)? {
                    literal @ 0..256 => self.out.push(literal as u8),
                    256 => self.block = Block::None(self.last),
                    length => {
                        let i = usize::from(length - 257);
                        let base = *LENGTHS.get(i).ok_or_else(|| bad("a wrong length"))?;
                        let length = usize::from(base) + self.bits.take(LENGTH_BITS[i].into())? as usize;
                        let i = usize::from(codes.1.next(&mut self.bits)?);
                        let base = *DISTANCES.get(i).ok_or_else(|| bad("a wrong distance"))?;
                        let extra = (i as u32 / 2).saturating_sub(1);
                        let distance = usize::from(base) + self.bits.take(extra)? as usize;
                        let from = self.out.len().checked_sub(distance);
                        let from = from.ok_or_else(|| bad("a copy from before the start"))?;
                        for i in from..from + length {
                            self.out.push(self.out[i]);
                        }
                    }
                },
            }
        }
        Ok(())
    }
}

impl<R: Read> Read for Gzip<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.given == self.out.len() {
            self.more()?;
        }
        let n = buf.len().min(self.out.len() - self.given);
        buf[..n].copy_from_slice(&self.out[self.given..self.given + n]);
        self.given += n;
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;
    use std::process::{Command, Stdio};

    fn gzip(data: &[u8], level: &str) -> Option<Vec<u8>> {
        let mut child = Command::new("gzip")
            .args(["-c", level])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .ok()?;
        let (mut stdin, data) = (child.stdin.take()?, data.to_vec());
        let writer = std::thread::spawn(move || stdin.write_all(&data));
        let out = child.wait_with_output().ok()?;
        writer.join().unwrap().unwrap();
        Some(out.stdout)
    }

    fn gunzip(data: &[u8]) -> io::Result<Vec<u8>> {
        let mut out = Vec::new();
        Gzip::new(data).read_to_end(&mut out).map(|_| out)
    }

    #[test]
    fn decodes_what_gzip_writes() {
        // Numbers that look random, and text that repeats, near and far.
        let mut x = 1u32;
        let mut random = || {
            x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (x >> 24) as u8
        };
        let noise: Vec<u8> = (0..200_000).map(|_| random()).collect();
        let text = include_bytes!("gzip.rs").repeat(20);
        let mixed: Vec<u8> =
            noise.chunks(1000).zip(text.chunks(3000)).flat_map(|(a, b)| [a, b].concat()).collect();
        for data in [&b""[..], b"a", &[0; 100_000], &noise, &text, &mixed] {
            for level in ["-1", "-6", "-9"] {
                let Some(packed) = gzip(data, level) else { return eprintln!("skipping: gzip not found") };
                assert!(gunzip(&packed).unwrap() == data, "{} bytes, {level}", data.len());
                assert!(gunzip(&[&packed[..], &packed].concat()).unwrap() == data.repeat(2));
                assert!(gunzip(&[&packed[..], &[0; 100]].concat()).unwrap() == data);
                assert!(gunzip(&packed[..packed.len() - 9]).is_err());
            }
        }
    }

    #[test]
    fn refuses_what_is_not_gzip() {
        assert!(gunzip(b"").is_err());
        assert!(gunzip(b"<html></html>").is_err());
        // Whatever comes, it must not panic.
        let mut x = 7u32;
        for _ in 0..2000 {
            let mut data = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0];
            for _ in 0..60 {
                x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                data.push((x >> 24) as u8);
            }
            let _ = gunzip(&data);
        }
    }
}
