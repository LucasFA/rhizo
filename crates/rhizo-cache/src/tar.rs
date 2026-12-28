//! Unpacking tar files: the ustar format, with the extensions of pax and GNU
//! for long names. Only what a NAR can hold is kept: files, whether they are
//! executable, links and directories.

use std::fs;
use std::io::{self, Read};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};

const BLOCK: usize = 512;

fn bad(what: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("tar: {what}"))
}

/// A field that ends at the first null byte.
fn text(field: &[u8]) -> Vec<u8> {
    field.split(|b| *b == 0).next().unwrap_or_default().to_vec()
}

/// An octal number, or for large ones GNU's binary.
fn number(field: &[u8]) -> io::Result<u64> {
    if field[0] & 0x80 != 0 {
        let (high, low) = field.split_at(field.len() - 8);
        if high[1..].iter().any(|b| *b != 0) || high[0] != 0x80 {
            return Err(bad("a number is too large"));
        }
        return Ok(u64::from_be_bytes(low.try_into().expect("8 bytes")));
    }
    let digits = std::str::from_utf8(field).map_err(|_| bad("not a number"))?;
    let digits = digits.trim_matches(['\0', ' ']);
    if digits.is_empty() { Ok(0) } else { u64::from_str_radix(digits, 8).map_err(|_| bad("not a number")) }
}

/// The records of a pax header: `length key=value`, and a line feed.
fn pax(mut data: &[u8]) -> io::Result<Vec<(Vec<u8>, Vec<u8>)>> {
    let mut records = Vec::new();
    while !data.is_empty() {
        let split = || {
            let space = data.iter().position(|b| *b == b' ')?;
            let length: usize = std::str::from_utf8(&data[..space]).ok()?.parse().ok()?;
            let record = data.get(space + 1..length)?.strip_suffix(b"\n")?;
            let equals = record.iter().position(|b| *b == b'=')?;
            Some((length, (record[..equals].to_vec(), record[equals + 1..].to_vec())))
        };
        let (length, record) = split().ok_or_else(|| bad("a broken pax header"))?;
        records.push(record);
        data = &data[length..];
    }
    Ok(records)
}

/// `name` under `root`, with the directories that it is in. Names may not
/// leave `root`, also not through a link.
pub fn inside(root: &Path, name: &[u8]) -> io::Result<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let (mut path, mut parts) = (root.to_owned(), Vec::new());
    for part in name.split(|b| *b == b'/') {
        match part {
            b"" | b"." => {}
            b".." => return Err(bad(format!("{} is outside of it", String::from_utf8_lossy(name)))),
            part => parts.push(std::ffi::OsStr::from_bytes(part)),
        }
    }
    for (i, part) in parts.iter().enumerate() {
        path.push(part);
        if i + 1 < parts.len() {
            match fs::symlink_metadata(&path) {
                Ok(m) if m.is_dir() => {}
                Ok(_) => return Err(bad(format!("{} is not a directory", path.display()))),
                Err(_) => fs::create_dir(&path)?,
            }
        }
    }
    Ok(path)
}

/// Makes room for a file, since a later one with the same name wins.
pub(crate) fn clear(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(_) => Ok(()),
    }
}

/// Unpacks into `dest`, an empty directory. Gives the time (in seconds since
/// 1970) of what was changed last.
pub fn unpack(mut from: impl Read, dest: &Path) -> io::Result<u64> {
    // Of the next file, from headers before its own.
    let (mut long_name, mut long_link, mut long_size, mut long_time) = (None, None, None, None);
    let (mut any, mut newest) = (false, 0);
    loop {
        let mut header = [0u8; BLOCK];
        match from.read(&mut header)? {
            // Some don't end with the empty blocks that they should.
            0 if any => return Ok(newest),
            n => from.read_exact(&mut header[n..])?,
        }
        if header == [0; BLOCK] {
            // Read to the end, so that a broken compressed file is noticed.
            return io::copy(&mut from, &mut io::sink()).map(|_| newest);
        }
        let sum: u64 = header.iter().map(|b| u64::from(*b)).sum();
        let own: u64 = header[148..156].iter().map(|b| u64::from(*b)).sum();
        if number(&header[148..156])? != sum - own + 8 * u64::from(b' ') {
            return Err(bad("a wrong checksum"));
        }
        any = true;

        let kind = header[156];
        let is_extension = matches!(kind, b'x' | b'g' | b'L' | b'K');
        let size = match long_size {
            Some(size) if !is_extension => size,
            _ => number(&header[124..136])?,
        };
        let mut data = (&mut from).take(size);
        if is_extension {
            let mut extension = Vec::new();
            if size > 1 << 20 {
                return Err(bad("a header is too large"));
            }
            data.read_to_end(&mut extension)?;
            match kind {
                b'L' => long_name = Some(text(&extension)),
                b'K' => long_link = Some(text(&extension)),
                // Of all files: only comments are common.
                b'g' => {}
                _ => {
                    for (key, value) in pax(&extension)? {
                        match &*key {
                            b"path" => long_name = Some(value),
                            b"linkpath" => long_link = Some(value),
                            b"size" => {
                                let n = std::str::from_utf8(&value).ok().and_then(|n| n.parse().ok());
                                long_size = Some(n.ok_or_else(|| bad("a wrong size"))?);
                            }
                            b"mtime" => {
                                // It can have a fraction.
                                let whole = value.split(|b| *b == b'.').next().unwrap_or_default();
                                let n = std::str::from_utf8(whole).ok().and_then(|n| n.parse::<i64>().ok());
                                let n = n.ok_or_else(|| bad("a wrong time"))?;
                                long_time = Some(u64::try_from(n).unwrap_or(0));
                            }
                            _ => {}
                        }
                    }
                }
            }
        } else {
            let mut name = text(&header[..100]);
            // GNU's old format has other things there.
            if header[257..263] == *b"ustar\0" && header[345] != 0 {
                name = [text(&header[345..500]), name].join(&b'/');
            }
            let name = long_name.take().unwrap_or(name);
            let link = long_link.take().unwrap_or_else(|| text(&header[157..257]));
            long_size = None;
            newest = newest.max(match long_time.take() {
                Some(time) => time,
                None => number(&header[136..148])?,
            });
            let path = inside(dest, &name)?;
            match kind {
                b'5' => {
                    if !fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir()) {
                        clear(&path)?;
                        fs::create_dir(&path)?;
                    }
                }
                _ if path == dest => return Err(bad("a file without a name")),
                b'0' | 0 | b'7' => {
                    clear(&path)?;
                    let mut file = fs::File::create_new(&path)?;
                    if io::copy(&mut data, &mut file)? != size {
                        return Err(bad("it is cut short"));
                    }
                    let executable = number(&header[100..108])? & 0o100 != 0;
                    file.set_permissions(fs::Permissions::from_mode(if executable { 0o755 } else { 0o644 }))?;
                }
                b'1' => {
                    let from = inside(dest, &link)?;
                    if from != path {
                        clear(&path)?;
                        fs::hard_link(from, &path)?;
                    }
                }
                b'2' => {
                    clear(&path)?;
                    symlink(<std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(&link), &path)?;
                }
                kind => return Err(bad(format!("files of kind {:?} are not supported", kind as char))),
            }
        }
        // To the next block, also if the data was not wanted.
        let rest = data.limit() + size.next_multiple_of(BLOCK as u64) - size;
        if io::copy(&mut (&mut from).take(rest), &mut io::sink())? != rest {
            return Err(bad("it is cut short"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> TempDir {
            let dir = std::env::temp_dir().join(format!("rhizo-tar-{name}-{}", std::process::id()));
            fs::create_dir_all(&dir).unwrap();
            TempDir(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn unpacks_what_tar_packs() {
        let dir = TempDir::new("pack");
        let src = dir.0.join("src");
        let deep = src.join("a-long-directory-name/".repeat(12));
        fs::create_dir_all(&deep).unwrap();
        fs::create_dir(src.join("empty")).unwrap();
        fs::write(deep.join("n".repeat(200)), "long").unwrap();
        fs::write(src.join("exact"), [7; 1024]).unwrap();
        fs::write(src.join("run"), "#!/bin/sh\n").unwrap();
        fs::set_permissions(src.join("run"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(src.join("ünï"), "").unwrap();
        symlink("run", src.join("link")).unwrap();
        symlink("t".repeat(300), src.join("long-link")).unwrap();
        fs::hard_link(src.join("run"), src.join("hard")).unwrap();
        for format in ["gnu", "pax", "oldgnu"] {
            let mut tar = Command::new("tar");
            tar.arg(format!("--format={format}")).arg("-C").arg(&src).args(["-c", "."]);
            let Ok(out) = tar.output() else { return eprintln!("skipping: tar not found") };
            assert!(out.status.success());
            let to = dir.0.join(format);
            fs::create_dir(&to).unwrap();
            unpack(&*out.stdout, &to).unwrap();
            assert_eq!(rhizo_core::nar::hash_path(&to).unwrap(), rhizo_core::nar::hash_path(&src).unwrap());
            for cut in [100, 512, 1500, 5000] {
                let to = dir.0.join(format!("{format}-{cut}"));
                fs::create_dir(&to).unwrap();
                assert!(unpack(&out.stdout[..cut], &to).is_err() || cut == 512, "{format} {cut}");
            }
        }
    }

    fn header(name: &str, kind: u8, link: &str) -> Vec<u8> {
        let mut h = vec![0; BLOCK];
        h[..name.len()].copy_from_slice(name.as_bytes());
        h[124..135].copy_from_slice(b"00000000000");
        h[156] = kind;
        h[157..157 + link.len()].copy_from_slice(link.as_bytes());
        let sum: u32 = h.iter().map(|b| u32::from(*b)).sum::<u32>() + 8 * 32;
        h[148..155].copy_from_slice(format!("{sum:07o}").as_bytes());
        h
    }

    #[test]
    fn stays_inside() {
        let dir = TempDir::new("escape");
        let to = dir.0.join("to");
        for (i, files) in [
            vec![("../out", b'0', "")],
            vec![("a/../../out", b'0', "")],
            vec![("up", b'2', ".."), ("up/out", b'0', "")],
            vec![("up", b'2', ".."), ("up/out", b'5', "")],
            vec![("hard", b'1', "../secret")],
        ]
        .into_iter()
        .enumerate()
        {
            fs::write(dir.0.join("secret"), "x").unwrap();
            fs::create_dir(&to).unwrap();
            let tar: Vec<u8> =
                files.iter().flat_map(|(name, kind, link)| header(name, *kind, link)).collect();
            assert!(unpack(&*tar, &to).is_err(), "{i}");
            assert!(!dir.0.join("out").exists(), "{i}");
            fs::remove_dir_all(&to).unwrap();
        }
        // An absolute name is relative to where it goes.
        fs::create_dir(&to).unwrap();
        unpack(&*header("/etc", b'0', ""), &to).unwrap();
        assert!(to.join("etc").is_file());
        // A file that replaces a link doesn't write through it.
        let tar = [header("etc", b'2', "../secret"), header("etc", b'0', "")].concat();
        unpack(&*tar, &to).unwrap();
        assert_eq!(fs::read(dir.0.join("secret")).unwrap(), b"x");
    }
}
