//! The Nix Archive (NAR) format.
//!
//! A NAR is a deterministic serialization of a file system tree. It has no
//! timestamps, owners or permissions other than the executable bit, and
//! directory entries are sorted by name. Every token is a string: a
//! little-endian `u64` length, the bytes, then zero padding to 8 bytes.
//!
//! ```text
//! nar   = "nix-archive-1" node
//! node  = "(" "type" ( regular | symlink | directory ) ")"
//! regular   = "regular" [ "executable" "" ] "contents" <bytes>
//! symlink   = "symlink" "target" <target>
//! directory = "directory" { "entry" "(" "name" <name> "node" node ")" }
//! ```

use std::ffi::OsStr;
use std::fs::{self, FileTimes};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::time::{Duration, UNIX_EPOCH};

use sha2::{Digest, Sha256};

use crate::hash::Sha256Hash;

pub const MAGIC: &str = "nix-archive-1";

fn write_len(w: &mut impl Write, len: u64) -> io::Result<()> {
    w.write_all(&len.to_le_bytes())
}

fn write_padding(w: &mut impl Write, len: u64) -> io::Result<()> {
    let pad = (8 - len % 8) % 8;
    w.write_all(&[0u8; 8][..pad as usize])
}

fn write_str(w: &mut impl Write, s: &[u8]) -> io::Result<()> {
    write_len(w, s.len() as u64)?;
    w.write_all(s)?;
    write_padding(w, s.len() as u64)
}

/// Writes the NAR serialization of `path` (not following a top-level
/// symlink) to `w`.
pub fn dump(path: &Path, w: &mut impl Write) -> io::Result<()> {
    dump_some(path, w, &mut |_| true)
}

/// As `dump`, without the files below `path` that `keep` refuses.
pub fn dump_some(path: &Path, w: &mut impl Write, keep: &mut impl FnMut(&Path) -> bool) -> io::Result<()> {
    write_str(w, MAGIC.as_bytes())?;
    dump_node(path, w, keep)
}

fn dump_node(path: &Path, w: &mut impl Write, keep: &mut impl FnMut(&Path) -> bool) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    let ft = meta.file_type();
    write_str(w, b"(")?;
    write_str(w, b"type")?;
    if ft.is_file() {
        write_str(w, b"regular")?;
        if meta.permissions().mode() & 0o100 != 0 {
            write_str(w, b"executable")?;
            write_str(w, b"")?;
        }
        write_str(w, b"contents")?;
        let len = meta.len();
        write_len(w, len)?;
        let copied = io::copy(&mut fs::File::open(path)?, w)?;
        if copied != len {
            return Err(io::Error::other(format!("{} changed size while being archived", path.display())));
        }
        write_padding(w, len)?;
    } else if ft.is_symlink() {
        write_str(w, b"symlink")?;
        write_str(w, b"target")?;
        write_str(w, fs::read_link(path)?.as_os_str().as_bytes())?;
    } else if ft.is_dir() {
        write_str(w, b"directory")?;
        let mut names: Vec<_> =
            fs::read_dir(path)?.map(|e| e.map(|e| e.file_name())).collect::<io::Result<_>>()?;
        names.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
        for name in names {
            let path = path.join(&name);
            if !keep(&path) {
                continue;
            }
            write_str(w, b"entry")?;
            write_str(w, b"(")?;
            write_str(w, b"name")?;
            write_str(w, name.as_bytes())?;
            write_str(w, b"node")?;
            dump_node(&path, w, keep)?;
            write_str(w, b")")?;
        }
    } else {
        return Err(io::Error::other(format!(
            "{}: unsupported file type (only regular files, symlinks and directories)",
            path.display()
        )));
    }
    write_str(w, b")")
}

/// The NAR serialization of a file that isn't executable, given its contents.
pub fn of_file(contents: &[u8]) -> Vec<u8> {
    let mut nar = Vec::new();
    for s in [MAGIC.as_bytes(), b"(", b"type", b"regular", b"contents", contents, b")"] {
        write_str(&mut nar, s).expect("writing to memory");
    }
    nar
}

/// The SHA-256 of `path`'s NAR serialization: Nix's "NAR hash".
pub fn hash_path(path: &Path) -> io::Result<(Sha256Hash, u64)> {
    struct Counting(Sha256, u64);
    impl Write for Counting {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.update(buf);
            self.1 += buf.len() as u64;
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut w = Counting(Sha256::new(), 0);
    dump(path, &mut w)?;
    Ok((w.0.finalize().into(), w.1))
}

// ---------------------------------------------------------------------------
// Restoring

/// The longest token other than file contents: symlink targets are at most
/// `PATH_MAX` (4096) bytes. Bounding tokens keeps a hostile NAR from making
/// us allocate without limit.
const MAX_TOKEN: u64 = 4096;

/// The modification time of every file in the store: one second after the
/// epoch, as Nix sets it.
const STORE_MTIME: Duration = Duration::from_secs(1);

fn bad(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("invalid NAR: {}", msg.into()))
}

/// Hashes and counts everything read through it.
struct HashingReader<R> {
    inner: R,
    hasher: Sha256,
    len: u64,
}

impl<R: Read> Read for HashingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.hasher.update(&buf[..n]);
        self.len += n as u64;
        Ok(n)
    }
}

fn read_u64(r: &mut impl Read) -> io::Result<u64> {
    let mut b = [0u8; 8];
    r.read_exact(&mut b)?;
    Ok(u64::from_le_bytes(b))
}

fn read_padding(r: &mut impl Read, len: u64) -> io::Result<()> {
    let mut pad = [0u8; 8];
    let n = ((8 - len % 8) % 8) as usize;
    r.read_exact(&mut pad[..n])?;
    if pad[..n].iter().any(|&b| b != 0) {
        return Err(bad("non-zero padding"));
    }
    Ok(())
}

fn read_token(r: &mut impl Read) -> io::Result<Vec<u8>> {
    let len = read_u64(r)?;
    if len > MAX_TOKEN {
        return Err(bad(format!("token of {len} bytes")));
    }
    let mut v = vec![0u8; len as usize];
    r.read_exact(&mut v)?;
    read_padding(r, len)?;
    Ok(v)
}

fn expect(r: &mut impl Read, token: &str) -> io::Result<()> {
    let got = read_token(r)?;
    if got != token.as_bytes() {
        return Err(bad(format!("expected {token:?}, found {:?}", String::from_utf8_lossy(&got))));
    }
    Ok(())
}

fn set_store_times(f: &fs::File) -> io::Result<()> {
    let t = UNIX_EPOCH + STORE_MTIME;
    f.set_times(FileTimes::new().set_accessed(t).set_modified(t))
}

/// Unpacks a NAR from `r` into `dest`, which must not exist yet, and returns
/// the NAR's hash and size. The result is canonical for a store: files are
/// read-only (`0444`, or `0555` if executable), directories `0555`, and
/// modification times are 1. Symlink times are left alone.
///
/// The caller must still compare the returned hash with the one it trusts,
/// and should unpack into a temporary location until it has.
pub fn restore(r: impl Read, dest: &Path) -> io::Result<(Sha256Hash, u64)> {
    let mut r = HashingReader { inner: r, hasher: Sha256::new(), len: 0 };
    expect(&mut r, MAGIC)?;
    restore_node(&mut r, dest)?;
    if r.inner.read(&mut [0u8; 1])? != 0 {
        return Err(bad("trailing data"));
    }
    Ok((r.hasher.finalize().into(), r.len))
}

fn valid_entry_name(name: &[u8]) -> bool {
    !name.is_empty() && name != b"." && name != b".." && !name.contains(&b'/') && !name.contains(&0)
}

fn restore_node(r: &mut impl Read, path: &Path) -> io::Result<()> {
    expect(r, "(")?;
    expect(r, "type")?;
    match read_token(r)?.as_slice() {
        b"regular" => {
            let mut tok = read_token(r)?;
            let executable = tok == b"executable";
            if executable {
                expect(r, "")?;
                tok = read_token(r)?;
            }
            if tok != b"contents" {
                return Err(bad("expected \"contents\""));
            }
            let len = read_u64(r)?;
            let mut f = fs::File::create_new(path)?;
            if io::copy(&mut r.take(len), &mut f)? != len {
                return Err(bad("truncated file contents"));
            }
            read_padding(r, len)?;
            set_store_times(&f)?;
            f.set_permissions(fs::Permissions::from_mode(if executable { 0o555 } else { 0o444 }))?;
            expect(r, ")")
        }
        b"symlink" => {
            expect(r, "target")?;
            symlink(OsStr::from_bytes(&read_token(r)?), path)?;
            expect(r, ")")
        }
        b"directory" => {
            fs::create_dir(path)?;
            let mut prev: Option<Vec<u8>> = None;
            loop {
                match read_token(r)?.as_slice() {
                    b")" => break,
                    b"entry" => {}
                    _ => return Err(bad("expected \"entry\" or \")\"")),
                }
                expect(r, "(")?;
                expect(r, "name")?;
                let name = read_token(r)?;
                if !valid_entry_name(&name) {
                    return Err(bad(format!("entry name {:?}", String::from_utf8_lossy(&name))));
                }
                if prev.as_ref().is_some_and(|p| *p >= name) {
                    return Err(bad("directory entries not sorted or not unique"));
                }
                expect(r, "node")?;
                restore_node(r, &path.join(OsStr::from_bytes(&name)))?;
                expect(r, ")")?;
                prev = Some(name);
            }
            let d = fs::File::open(path)?;
            set_store_times(&d)?;
            d.set_permissions(fs::Permissions::from_mode(0o555))
        }
        other => Err(bad(format!("node type {:?}", String::from_utf8_lossy(other)))),
    }
}

/// Deletes a tree that may contain read-only directories, as a restored
/// store path does.
pub fn remove_tree(path: &Path) -> io::Result<()> {
    fn make_writable(p: &Path) -> io::Result<()> {
        let meta = fs::symlink_metadata(p)?;
        if meta.is_dir() {
            fs::set_permissions(p, fs::Permissions::from_mode(0o755))?;
            for e in fs::read_dir(p)? {
                make_writable(&e?.path())?;
            }
        }
        Ok(())
    }
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
        Ok(m) if m.is_dir() => {
            make_writable(path)?;
            fs::remove_dir_all(path)
        }
        Ok(_) => fs::remove_file(path),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strings_are_padded() {
        let mut v = Vec::new();
        write_str(&mut v, b"abc").unwrap();
        assert_eq!(v, [3, 0, 0, 0, 0, 0, 0, 0, b'a', b'b', b'c', 0, 0, 0, 0, 0]);
        let mut v = Vec::new();
        write_str(&mut v, b"").unwrap();
        assert_eq!(v, [0; 8]);
    }

    fn temp(tag: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("rhizo-nar-{tag}-{}", std::process::id()));
        remove_tree(&p).unwrap();
        fs::create_dir_all(&p).unwrap();
        p
    }

    /// Builds a NAR by hand from tokens, with contents given as raw tokens too.
    fn nar(tokens: &[&[u8]]) -> Vec<u8> {
        let mut v = Vec::new();
        for t in tokens {
            write_str(&mut v, t).unwrap();
        }
        v
    }

    #[test]
    fn restore_roundtrips_and_canonicalizes() {
        let t = temp("rt");
        let src = t.join("src");
        fs::create_dir_all(src.join("d/e")).unwrap();
        fs::write(src.join("d/e/f"), b"deep").unwrap();
        fs::write(src.join("x.sh"), b"#!/bin/sh\n").unwrap();
        fs::set_permissions(src.join("x.sh"), fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(src.join("empty"), b"").unwrap();
        symlink("d/e/f", src.join("l")).unwrap();
        let mut a = Vec::new();
        dump(&src, &mut a).unwrap();

        let out = t.join("out");
        let (h, n) = restore(a.as_slice(), &out).unwrap();
        assert_eq!((h, n), (crate::hash::sha256(&a), a.len() as u64));
        let mut b = Vec::new();
        dump(&out, &mut b).unwrap();
        assert!(a == b);

        let mode = |p: &str| fs::symlink_metadata(out.join(p)).unwrap().permissions().mode() & 0o777;
        assert_eq!((mode("x.sh"), mode("empty"), mode("d"), mode("")), (0o555, 0o444, 0o555, 0o555));
        let mtime = fs::metadata(out.join("d/e/f")).unwrap().modified().unwrap();
        assert_eq!(mtime, UNIX_EPOCH + STORE_MTIME);
        remove_tree(&t).unwrap();
        assert!(!t.exists());
    }

    #[test]
    fn restore_rejects_hostile_input() {
        let t = temp("bad");
        let entry = |name: &'static [u8]| -> Vec<&'static [u8]> {
            vec![
                b"entry",
                b"(",
                b"name",
                name,
                b"node",
                b"(",
                b"type",
                b"regular",
                b"contents",
                b"x",
                b")",
                b")",
            ]
        };
        let dir = |entries: Vec<Vec<&'static [u8]>>| {
            let mut v: Vec<&[u8]> = vec![MAGIC.as_bytes(), b"(", b"type", b"directory"];
            v.extend(entries.into_iter().flatten());
            v.push(b")");
            nar(&v)
        };
        let cases: Vec<(&str, Vec<u8>)> = vec![
            ("dotdot", dir(vec![entry(b"..")])),
            ("slash", dir(vec![entry(b"a/b")])),
            ("unsorted", dir(vec![entry(b"b"), entry(b"a")])),
            ("duplicate", dir(vec![entry(b"a"), entry(b"a")])),
            ("trailing", [dir(vec![]), vec![0]].concat()),
            ("magic", nar(&[b"nix-archive-2", b"("])),
            ("truncated", dir(vec![entry(b"a")])[..60].to_vec()),
        ];
        for (i, (what, bytes)) in cases.into_iter().enumerate() {
            let r = restore(bytes.as_slice(), &t.join(i.to_string()));
            assert!(r.is_err(), "{what} accepted");
        }
        remove_tree(&t).unwrap();
    }
}
