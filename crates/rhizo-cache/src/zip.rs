//! Unpacking zip files. Like for tar files, only what a NAR can hold is kept.

use std::fs;
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;

use crate::gzip::Gzip;
use crate::tar::{clear, inside};

fn bad(what: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("zip: {what}"))
}

/// Unpacks into `dest`, an empty directory. Gives the time (in seconds since
/// 1970) of what was changed last.
pub fn unpack(zip: &[u8], dest: &Path) -> io::Result<u64> {
    let short = || bad("it is cut short");
    let bytes = |at: usize, n: usize| at.checked_add(n).and_then(|end| zip.get(at..end)).ok_or_else(short);
    let number = |at: usize, n: usize| -> io::Result<usize> {
        Ok(bytes(at, n)?.iter().rev().fold(0, |sum, b| sum << 8 | usize::from(*b)))
    };
    // The list of files is at the end, before a comment.
    let end =
        zip.windows(22).rposition(|w| w.starts_with(b"PK\x05\x06")).ok_or_else(|| bad("not a zip file"))?;
    let (count, mut at) = (number(end + 10, 2)?, number(end + 16, 4)?);
    if count == 0xffff || at == 0xffff_ffff {
        return Err(bad("files with so much in them are not supported"));
    }
    let mut newest = 0;
    for _ in 0..count {
        if bytes(at, 4)? != b"PK\x01\x02" {
            return Err(bad("the list of files is broken"));
        }
        let (flags, method) = (number(at + 8, 2)?, number(at + 10, 2)?);
        let (packed, size) = (number(at + 20, 4)?, number(at + 24, 4)?);
        let (name, extra, comment) = (number(at + 28, 2)?, number(at + 30, 2)?, number(at + 32, 2)?);
        let (attributes, header) = (number(at + 38, 4)?, number(at + 42, 4)?);
        let is_unix = matches!(number(at + 5, 1)?, 3 | 19);
        let time = time(number(at + 14, 2)?, number(at + 12, 2)?, bytes(at + 46 + name, extra)?);
        let name = bytes(at + 46, name)?;
        at += 46 + name.len() + extra + comment;

        newest = newest.max(time);
        let shown = String::from_utf8_lossy(name);
        if flags & 1 != 0 {
            return Err(bad(format!("{shown} is encrypted")));
        }
        let mode = if is_unix { attributes >> 16 } else { 0 };
        let path = inside(dest, name)?;
        if name.ends_with(b"/") || mode & 0o170000 == 0o040000 {
            if !fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir()) {
                clear(&path)?;
                fs::create_dir(&path)?;
            }
            continue;
        }
        if path == dest {
            return Err(bad("a file without a name"));
        }
        // It has its name twice, and other extras than in the list.
        let data = header + 30 + number(header + 26, 2)? + number(header + 28, 2)?;
        let data = bytes(data, packed)?;
        let mut contents: Box<dyn Read> = match method {
            0 => Box::new(data),
            8 => Box::new(Gzip::only_deflate(data).take(size as u64)),
            n => return Err(bad(format!("{shown} is compressed in a way ({n}) that is not supported"))),
        };
        clear(&path)?;
        if mode & 0o170000 == 0o120000 {
            let mut target = Vec::new();
            contents.read_to_end(&mut target)?;
            symlink(std::ffi::OsStr::from_bytes(&target), &path)?;
            continue;
        }
        let mut file = fs::File::create_new(&path)?;
        if io::copy(&mut contents, &mut file)? != size as u64 {
            return Err(bad(format!("{shown} has another size than it says")));
        }
        file.set_permissions(fs::Permissions::from_mode(if mode & 0o100 != 0 { 0o755 } else { 0o644 }))?;
    }
    Ok(newest)
}

/// In seconds since 1970, from an extra field if there is one, or else in the
/// format of DOS, which doesn't say for which time zone.
fn time(date: usize, time: usize, mut extra: &[u8]) -> u64 {
    while let [a, b, low, high, rest @ ..] = extra {
        let field = &rest[..rest.len().min(usize::from(*high) << 8 | usize::from(*low))];
        if let ([b'U', b'T'], [flags, seconds @ ..]) = ([*a, *b], field) {
            if let (1, Some(seconds)) = (flags & 1, seconds.first_chunk::<4>()) {
                return u32::from_le_bytes(*seconds).into();
            }
        }
        extra = &rest[field.len()..];
    }
    let (day, month, year) = (date & 31, date >> 5 & 15, 1980 + (date >> 9));
    // Years from March, so that a leap day is the last.
    let (years, months) = if month > 2 { (year, month - 3) } else { (year - 1, month + 9) };
    let days = years * 365 + years / 4 - years / 100 + years / 400 + (months * 153 + 2) / 5 + day;
    let seconds = (time >> 11) * 3600 + (time >> 5 & 63) * 60 + (time & 31) * 2;
    ((days - 719_469) * 86_400 + seconds) as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn unpacks_what_zip_packs() {
        let dir = std::env::temp_dir().join(format!("rhizo-zip-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let src = dir.join("src");
        fs::create_dir_all(src.join("deep/empty")).unwrap();
        fs::write(src.join("deep/text"), include_str!("zip.rs").repeat(9)).unwrap();
        fs::write(src.join("small"), "x").unwrap();
        fs::write(src.join("run"), "#!/bin/sh\n").unwrap();
        fs::set_permissions(src.join("run"), fs::Permissions::from_mode(0o755)).unwrap();
        symlink("deep/text", src.join("link")).unwrap();
        for (i, options) in [["-qry", "-9"], ["-qry", "-0"], ["-qryX", "-6"]].iter().enumerate() {
            let zip = dir.join(format!("{i}.zip"));
            let mut command = Command::new("zip");
            let Ok(out) = command.current_dir(&src).args(options).arg(&zip).arg(".").output() else {
                return eprintln!("skipping: zip not found");
            };
            assert!(out.status.success(), "{out:?}");
            let (zip, to) = (fs::read(&zip).unwrap(), dir.join(i.to_string()));
            fs::create_dir(&to).unwrap();
            let newest = unpack(&zip, &to).unwrap();
            assert_eq!(rhizo_core::nar::hash_path(&to).unwrap(), rhizo_core::nar::hash_path(&src).unwrap());
            let now = std::time::UNIX_EPOCH.elapsed().unwrap().as_secs();
            // Without the extra field, it could be in any time zone.
            assert!(newest.abs_diff(now) < if i == 2 { 90_000 } else { 60 }, "{newest}");
            for cut in 0..zip.len().min(600) {
                let to = dir.join("cut");
                fs::create_dir(&to).unwrap();
                assert!(unpack(&zip[..cut], &to).is_err());
                fs::remove_dir_all(&to).unwrap();
            }
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn times_of_dos() {
        assert_eq!(time(0x5c9c, 0x6b2f, b""), 1_777_382_730, "2026-04-28 13:25:30");
        assert_eq!(time(1 << 5 | 1, 0, b""), 315_532_800, "1980-01-01");
        assert_eq!(time(0, 0, b"ab\x01\x00xUT\x05\x00\x01\x04\x03\x02\x01"), 0x0102_0304);
    }
}
