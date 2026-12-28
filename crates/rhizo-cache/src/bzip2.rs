//! Decoding bzip2. It has no specification; this follows what the original
//! program writes. Checksums are not looked at, as for gzip.

use std::io::{self, BufRead, BufReader, Read};

fn bad(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("bzip2: {what}"))
}

/// Bits, from the highest of each byte.
struct Bits<R> {
    from: BufReader<R>,
    held: u64,
    count: u32,
}

impl<R: Read> Bits<R> {
    /// The next `n` bits, at most 32.
    fn take(&mut self, n: u32) -> io::Result<u32> {
        while self.count < n {
            let byte = *self.from.fill_buf()?.first().ok_or_else(|| bad("it is cut short"))?;
            self.from.consume(1);
            self.held = self.held << 8 | u64::from(byte);
            self.count += 8;
        }
        self.count -= n;
        Ok((self.held >> self.count & ((1 << n) - 1)) as u32)
    }

    fn bit(&mut self) -> io::Result<bool> {
        self.take(1).map(|b| b == 1)
    }

    fn at_end(&mut self) -> io::Result<bool> {
        Ok(self.count < 8 && self.from.fill_buf()?.is_empty())
    }
}

const LONGEST: usize = 20;

/// A Huffman code: for each length how many codes have it, and the symbols in
/// the order of their codes.
struct Huffman {
    counts: [u32; LONGEST + 1],
    symbols: Vec<u16>,
}

impl Huffman {
    fn new(lengths: &[u8]) -> Huffman {
        let mut counts = [0; LONGEST + 1];
        lengths.iter().for_each(|n| counts[usize::from(*n)] += 1);
        let mut symbols: Vec<u16> = (0..lengths.len() as u16).collect();
        symbols.sort_by_key(|s| lengths[usize::from(*s)]);
        Huffman { counts, symbols }
    }

    fn next<R: Read>(&self, bits: &mut Bits<R>) -> io::Result<u16> {
        let (mut code, mut first, mut index) = (0, 0, 0);
        for count in &self.counts[1..] {
            code = code << 1 | bits.take(1)?;
            first <<= 1;
            // `first` can only be larger if the lengths make no sense.
            if let Some(n) = code.checked_sub(first).filter(|n| n < count) {
                return self.symbols.get((index + n) as usize).copied().ok_or_else(|| bad("a wrong code"));
            }
            index += count;
            first += count;
        }
        Err(bad("a code that no symbol has"))
    }
}

/// The contents of a bzip2 file, which may have several parts.
pub struct Bzip2<R> {
    bits: Bits<R>,
    /// The most bytes that a block has here, or 0 between parts.
    limit: usize,
    started: bool,
    /// The bytes of the block, each with where the next one is in the bits
    /// above.
    block: Vec<u32>,
    next: u32,
    left: usize,
    /// The last byte, how often it came, and how often it is still to come.
    last: u8,
    run: u32,
    repeat: u32,
}

impl<R: Read> Bzip2<R> {
    pub fn new(from: R) -> Bzip2<R> {
        let bits = Bits { from: BufReader::with_capacity(64 * 1024, from), held: 0, count: 0 };
        let (limit, started, block) = (0, false, Vec::new());
        Bzip2 { bits, limit, started, block, next: 0, left: 0, last: 0, run: 0, repeat: 0 }
    }

    /// Whether there is another block, which is then decoded.
    fn start_block(&mut self) -> io::Result<bool> {
        loop {
            if self.limit == 0 {
                if self.started && self.bits.at_end()? {
                    return Ok(false);
                }
                let (magic, level) = (self.bits.take(24)?, self.bits.take(8)?);
                if magic != 0x42_5a_68 || !(0x31..=0x39).contains(&level) {
                    // As `bzip2` does, ignore what else follows.
                    return if self.started { Ok(false) } else { Err(bad("not a bzip2 file")) };
                }
                (self.limit, self.started) = ((level - 0x30) as usize * 100_000, true);
            }
            let magic = (self.bits.take(24)?, self.bits.take(24)?);
            self.bits.take(32)?; // A checksum.
            match magic {
                (0x31_41_59, 0x26_53_59) => return self.decode_block().map(|()| true),
                (0x17_72_45, 0x38_50_90) => {
                    self.bits.take(self.bits.count % 8)?;
                    self.limit = 0;
                }
                _ => return Err(bad("neither a block nor the end")),
            }
        }
    }

    fn decode_block(&mut self) -> io::Result<()> {
        let bits = &mut self.bits;
        if bits.bit()? {
            return Err(bad("made by a version before 0.9.5"));
        }
        let start = bits.take(24)? as usize;
        let mut recent = Vec::new();
        let rows = bits.take(16)?;
        for row in (0..16).filter(|row| rows >> (15 - row) & 1 == 1) {
            let columns = bits.take(16)?;
            recent.extend((0..16u8).filter(|c| columns >> (15 - c) & 1 == 1).map(|c| row as u8 * 16 + c));
        }
        let symbols = recent.len() + 2;

        let tables = bits.take(3)? as usize;
        let selectors = bits.take(15)?;
        if !(2..=6).contains(&tables) || recent.is_empty() {
            return Err(bad("a wrong number of codes"));
        }
        let mut order: Vec<u8> = (0..tables as u8).collect();
        let mut chosen = Vec::new();
        for _ in 0..selectors {
            let mut i = 0;
            while bits.bit()? {
                i += 1;
            }
            if i >= tables {
                return Err(bad("a code that isn't there"));
            }
            order[..=i].rotate_right(1);
            chosen.push(order[0]);
        }
        let mut codes = Vec::new();
        for _ in 0..tables {
            let mut length = bits.take(5)?;
            let mut lengths = Vec::new();
            for _ in 0..symbols {
                loop {
                    if !(1..=LONGEST as u32).contains(&length) {
                        return Err(bad("a code is too long"));
                    }
                    if !bits.bit()? {
                        break;
                    }
                    length = if bits.bit()? { length - 1 } else { length + 1 };
                }
                lengths.push(length as u8);
            }
            codes.push(Huffman::new(&lengths));
        }

        // Each code is for 50 symbols. 0 and 1 are the digits of how often the
        // most recent byte is repeated, and the last symbol is the end.
        self.block.clear();
        let (mut run, mut digit) = (0usize, 1usize);
        'all: for table in chosen {
            for _ in 0..50 {
                let symbol = usize::from(codes[usize::from(table)].next(bits)?);
                if symbol < 2 {
                    run += digit << symbol;
                    digit <<= 1;
                    if run > self.limit {
                        return Err(bad("a block is too large"));
                    }
                    continue;
                }
                self.block.resize(self.block.len() + run, recent[0].into());
                (run, digit) = (0, 1);
                if symbol == symbols - 1 {
                    self.left = self.block.len();
                    break 'all;
                }
                recent[..symbol].rotate_right(1);
                self.block.push(recent[0].into());
                if self.block.len() > self.limit {
                    return Err(bad("a block is too large"));
                }
            }
        }
        if self.block.len() > self.limit || start >= self.block.len() || self.left != self.block.len() {
            return Err(bad("a block has a wrong size"));
        }

        // The bytes are sorted by what follows them. Sorting them by themselves
        // gives the order in which they were.
        let mut places = [0u32; 256];
        self.block.iter().for_each(|b| places[*b as usize] += 1);
        let mut sum = 0;
        for place in &mut places {
            sum += std::mem::replace(place, sum);
        }
        for i in 0..self.block.len() {
            let place = &mut places[(self.block[i] & 0xff) as usize];
            self.block[*place as usize] |= (i as u32) << 8;
            *place += 1;
        }
        self.next = self.block[start] >> 8;
        (self.run, self.repeat) = (0, 0);
        Ok(())
    }
}

impl<R: Read> Read for Bzip2<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let mut n = 0;
        while n < buf.len() {
            if self.repeat > 0 {
                self.repeat -= 1;
            } else if self.left > 0 {
                let entry = self.block[self.next as usize];
                self.next = entry >> 8;
                self.left -= 1;
                let byte = entry as u8;
                if self.run == 4 {
                    // After four times the same byte, how often it comes again.
                    (self.run, self.repeat) = (0, byte.into());
                    continue;
                }
                self.run = if self.run > 0 && byte == self.last { self.run + 1 } else { 1 };
                self.last = byte;
            } else if n > 0 || !self.start_block()? {
                break;
            } else {
                continue;
            }
            buf[n] = self.last;
            n += 1;
        }
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;
    use std::process::{Command, Stdio};

    fn bzip2(data: &[u8], level: &str) -> Option<Vec<u8>> {
        let mut command = Command::new("bzip2");
        let mut child =
            command.args(["-c", level]).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().ok()?;
        let (mut stdin, data) = (child.stdin.take()?, data.to_vec());
        let writer = std::thread::spawn(move || stdin.write_all(&data));
        let out = child.wait_with_output().ok()?;
        writer.join().unwrap().unwrap();
        Some(out.stdout)
    }

    fn unpack(data: &[u8]) -> io::Result<Vec<u8>> {
        let mut out = Vec::new();
        Bzip2::new(data).read_to_end(&mut out).map(|_| out)
    }

    fn random(seed: u32) -> impl Iterator<Item = u8> {
        let next = |x: &u32| Some(x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223));
        std::iter::successors(Some(seed), next).map(|x| (x >> 24) as u8)
    }

    #[test]
    fn decodes_what_bzip2_writes() {
        let noise: Vec<u8> = random(1).take(250_000).collect();
        let text = include_bytes!("bzip2.rs").repeat(20);
        // Runs of all lengths near those that are special.
        let runs: Vec<u8> = (0..600).flat_map(|n| vec![n as u8 / 2; n]).collect();
        for data in [&b""[..], b"a", b"aaaa", b"aaaaa", &[0; 1_000_000], &noise, &text, &runs] {
            for level in ["-1", "-9"] {
                let Some(packed) = bzip2(data, level) else { return eprintln!("skipping: bzip2 not found") };
                assert!(unpack(&packed).unwrap() == data, "{} bytes, {level}", data.len());
                assert!(unpack(&[&packed[..], &packed].concat()).unwrap() == data.repeat(2));
                assert!(unpack(&[&packed[..], b"other things"].concat()).unwrap() == data);
                assert!(unpack(&packed[..packed.len() - 1]).is_err());
            }
        }
    }

    /// Whatever comes, it must not panic.
    #[test]
    fn refuses_what_is_not_bzip2() {
        assert!(unpack(b"").is_err());
        assert!(unpack(b"<html></html>").is_err());
        let Some(packed) = bzip2(&include_bytes!("bzip2.rs")[..2000], "-1") else {
            return eprintln!("skipping: bzip2 not found");
        };
        let mut bytes = random(7);
        for _ in 0..3000 {
            let mut data = packed.clone();
            for _ in 0..3 {
                let place = usize::from(bytes.next().unwrap()) * 256 + usize::from(bytes.next().unwrap());
                data[10 + place % (packed.len() - 10)] = bytes.next().unwrap();
            }
            let _ = unpack(&data);
        }
    }
}
