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

use std::fs;
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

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
    write_str(w, MAGIC.as_bytes())?;
    dump_node(path, w)
}

fn dump_node(path: &Path, w: &mut impl Write) -> io::Result<()> {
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
            write_str(w, b"entry")?;
            write_str(w, b"(")?;
            write_str(w, b"name")?;
            write_str(w, name.as_bytes())?;
            write_str(w, b"node")?;
            dump_node(&path.join(&name), w)?;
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
}
