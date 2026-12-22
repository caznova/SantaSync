//! The exact POSIX shapes the walker and state hardening use, over one seam so
//! the same logic compiles for Windows via std + ssync-win32. The unix impls
//! are the previous rustix calls verbatim; only the windows side is new.
use std::ffi::{OsStr, OsString};
use std::fs::{File, Metadata};
use std::io;
use std::path::Path;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum FileType {
    Directory,
    RegularFile,
    Symlink,
    Other,
}

impl FileType {
    pub(crate) fn from_raw_mode(m: u32) -> Self {
        match m & 0o170000 {
            0o040000 => Self::Directory,
            0o100000 => Self::RegularFile,
            0o120000 => Self::Symlink,
            _ => Self::Other,
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Stat {
    pub st_mode: u32,
    pub st_size: u64,
    pub st_dev: u64,
    pub st_ino: u64,
    pub st_ctime: i64,
    pub st_ctime_nsec: i64,
    pub st_mtime: i64,
    pub st_mtime_nsec: i64,
}

/// Journal bytes are the round-trip of `os_to_bytes` on a real name; unix
/// `from_bytes` accepted any byte string, so the encoding is unchecked too.
#[cfg(unix)]
pub(crate) fn os_from_bytes(b: &[u8]) -> &OsStr {
    use std::os::unix::ffi::OsStrExt;
    OsStr::from_bytes(b)
}

#[cfg(unix)]
pub(crate) fn os_from_vec(v: Vec<u8>) -> OsString {
    use std::os::unix::ffi::OsStringExt;
    OsString::from_vec(v)
}

#[cfg(windows)]
pub(crate) use ssync_win32::{os_from_bytes, os_from_vec};

pub(crate) fn os_to_bytes(s: &OsStr) -> &[u8] {
    s.as_encoded_bytes()
}

pub(crate) fn read_exact_at(f: &File, buf: &mut [u8], pos: u64) -> io::Result<()> {
    let mut read = 0;
    while read < buf.len() {
        match read_at(f, &mut buf[read..], pos + read as u64) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "failed to fill whole buffer",
                ));
            }
            Ok(n) => read += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => (),
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(unix)]
mod imp {
    use super::*;
    use rustix::fs::{
        AtFlags, Dir, Mode, OFlags, Stat as RawStat, fstat as raw_fstat, open as raw_open,
        openat as raw_openat, statat as raw_statat,
    };
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{DirBuilderExt, FileExt, MetadataExt};

    const DIR: OFlags = OFlags::RDONLY
        .union(OFlags::DIRECTORY)
        .union(OFlags::NOFOLLOW)
        .union(OFlags::CLOEXEC);

    fn stat_from_raw(s: RawStat) -> Stat {
        #[allow(clippy::unnecessary_cast)]
        Stat {
            st_mode: s.st_mode as u32,
            st_size: s.st_size.try_into().unwrap_or(0),
            st_dev: s.st_dev as u64,
            st_ino: s.st_ino as u64,
            st_ctime: s.st_ctime as i64,
            st_ctime_nsec: s.st_ctime_nsec as i64,
            st_mtime: s.st_mtime as i64,
            st_mtime_nsec: s.st_mtime_nsec as i64,
        }
    }

    pub(crate) fn open_dir(path: &Path, nofollow: bool) -> io::Result<File> {
        let flags = if nofollow { DIR } else { DIR - OFlags::NOFOLLOW };
        Ok(File::from(raw_open(path, flags, Mode::empty())?))
    }

    pub(crate) fn open_dir_at(parent: &File, name: &OsStr) -> io::Result<File> {
        Ok(File::from(raw_openat(parent, name, DIR, Mode::empty())?))
    }

    pub(crate) fn open_leaf_at(parent: &File, name: &OsStr) -> io::Result<File> {
        let flags =
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK | OFlags::NOCTTY;
        Ok(File::from(raw_openat(parent, name, flags, Mode::empty())?))
    }

    pub(crate) fn statat(parent: &File, name: &OsStr) -> io::Result<Stat> {
        Ok(stat_from_raw(raw_statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)?))
    }

    pub(crate) fn fstat(f: &File) -> io::Result<Stat> {
        Ok(stat_from_raw(raw_fstat(f)?))
    }

    pub(crate) fn read_dir(dir: &File) -> io::Result<Vec<OsString>> {
        Dir::read_from(dir)?
            .map(|e| {
                e.map(|e| OsStr::from_bytes(e.file_name().to_bytes()).to_owned())
                    .map_err(io::Error::from)
            })
            .collect()
    }

    pub(crate) fn file_id(f: &File) -> io::Result<(u64, u64)> {
        let m = f.metadata()?;
        Ok((m.dev(), m.ino()))
    }

    pub(crate) fn path_id(path: &Path, nofollow: bool) -> io::Result<(u64, u64)> {
        let m = if nofollow {
            path.symlink_metadata()?
        } else {
            path.metadata()?
        };
        Ok((m.dev(), m.ino()))
    }

    pub(crate) fn create_private_dir(path: &Path, recursive: bool) -> io::Result<()> {
        let mut b = std::fs::DirBuilder::new();
        b.recursive(recursive).mode(0o700).create(path)
    }

    pub(crate) fn is_private_dir(_path: &Path, m: &Metadata) -> bool {
        m.is_dir() && m.mode() & 0o077 == 0
    }

    pub(crate) fn is_private_file(_path: &Path, f: &File) -> bool {
        f.metadata()
            .is_ok_and(|m| m.is_file() && m.nlink() == 1 && m.mode() & 0o077 == 0)
    }

    pub(crate) fn open_private_file(path: &Path, create_new: bool) -> io::Result<File> {
        let create = if create_new {
            OFlags::CREATE | OFlags::EXCL
        } else {
            OFlags::empty()
        };
        let flags = create | OFlags::RDWR | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
        Ok(File::from(
            raw_open(path, flags, Mode::RUSR | Mode::WUSR).map_err(io::Error::from)?,
        ))
    }

    pub(crate) fn open_dir_handle(path: &Path) -> io::Result<File> {
        File::open(path)
    }

    pub(crate) fn read_at(f: &File, buf: &mut [u8], pos: u64) -> io::Result<usize> {
        FileExt::read_at(f, buf, pos)
    }
}

#[cfg(windows)]
mod imp {
    use super::*;
    use ssync_win32;

    fn from_identity(i: ssync_win32::FileIdentity) -> Stat {
        // FILETIME is 100ns ticks since 1601; stamps compare equality only.
        let sec = |t: i64| t / 10_000_000 - 116_444_736_00;
        let nsec = |t: i64| (t % 10_000_000) * 100;
        Stat {
            st_mode: if i.is_dir {
                0o040000
            } else if i.is_reparse {
                0o120000
            } else if i.is_file {
                0o100000
            } else {
                0
            },
            st_size: i.size,
            st_dev: i.dev,
            st_ino: i.ino,
            st_ctime: sec(i.ctime_100ns),
            st_ctime_nsec: nsec(i.ctime_100ns),
            st_mtime: sec(i.mtime_100ns),
            st_mtime_nsec: nsec(i.mtime_100ns),
        }
    }

    fn name_str(name: &OsStr) -> io::Result<&str> {
        name.to_str()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "non-UTF-8 name"))
    }

    pub(crate) fn open_dir(path: &Path, _nofollow: bool) -> io::Result<File> {
        // ponytail: leaf reparse points are refused in both cases; add
        // open_dir_follow to ssync-win32 if symlinked roots must be admitted.
        ssync_win32::open_dir_nofollow(path)
    }

    pub(crate) fn open_dir_at(parent: &File, name: &OsStr) -> io::Result<File> {
        ssync_win32::openat_dir_nofollow(parent, name_str(name)?)
    }

    pub(crate) fn open_leaf_at(parent: &File, name: &OsStr) -> io::Result<File> {
        ssync_win32::openat_file_nofollow_ro(parent, name_str(name)?)
    }

    pub(crate) fn statat(parent: &File, name: &OsStr) -> io::Result<Stat> {
        ssync_win32::statat_nofollow(parent, name_str(name)?)?
            .map(from_identity)
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
    }

    pub(crate) fn fstat(f: &File) -> io::Result<Stat> {
        Ok(from_identity(ssync_win32::file_info(f)?))
    }

    pub(crate) fn read_dir(dir: &File) -> io::Result<Vec<OsString>> {
        Ok(ssync_win32::read_dir_nofollow(dir)?
            .into_iter()
            .map(|(name, _)| name)
            .collect())
    }

    pub(crate) fn file_id(f: &File) -> io::Result<(u64, u64)> {
        let i = ssync_win32::file_info(f)?;
        Ok((i.dev, i.ino))
    }

    // ponytail: the nofollow flavor is kept on Windows too (ssync_win32::stat
    // never follows the leaf); a followed-leaf alias then reads as "replaced",
    // which fails toward refusal rather than acceptance.
    pub(crate) fn path_id(path: &Path, _nofollow: bool) -> io::Result<(u64, u64)> {
        let i = ssync_win32::stat(path)?;
        Ok((i.dev, i.ino))
    }

    pub(crate) fn create_private_dir(path: &Path, recursive: bool) -> io::Result<()> {
        if recursive {
            std::fs::create_dir_all(path)?;
        } else {
            std::fs::create_dir(path)?;
        }
        ssync_win32::lock_private_dacl(path)
    }

    pub(crate) fn is_private_dir(path: &Path, m: &Metadata) -> bool {
        m.is_dir() && ssync_win32::lock_private_dacl(path).is_ok()
    }

    pub(crate) fn is_private_file(path: &Path, f: &File) -> bool {
        // ponytail: creation enforces the private DACL and every check re-tightens
        // it (a foreign lock fails closed); a DACL query in ssync-win32 would make
        // this a pure read-back verification like the unix mode-bit check.
        ssync_win32::file_info(f).is_ok_and(|i| {
            i.is_file
                && i.nlink == 1
                && ssync_win32::lock_private_dacl(path).is_ok()
        })
    }

    pub(crate) fn open_private_file(path: &Path, create_new: bool) -> io::Result<File> {
        if create_new {
            let parent = ssync_win32::open_dir_nofollow(path.parent().ok_or_else(bad_path)?)?;
            let name = name_str(path.file_name().ok_or_else(bad_path)?)?;
            ssync_win32::create_new_at_nofollow(&parent, name)
        } else {
            ssync_win32::open_file_nofollow_rw(path)
        }
    }

    fn bad_path() -> io::Error {
        io::Error::new(io::ErrorKind::InvalidInput, "state path without parent or name")
    }

    pub(crate) fn open_dir_handle(path: &Path) -> io::Result<File> {
        ssync_win32::open_dir_nofollow(path)
    }

    pub(crate) fn read_at(f: &File, buf: &mut [u8], pos: u64) -> io::Result<usize> {
        use std::os::windows::fs::FileExt;
        f.seek_read(buf, pos)
    }
}

pub(crate) use imp::{
    create_private_dir, file_id, fstat, is_private_dir, is_private_file, open_dir, open_dir_at,
    open_dir_handle, open_leaf_at, open_private_file, path_id, read_at, read_dir, statat,
};
