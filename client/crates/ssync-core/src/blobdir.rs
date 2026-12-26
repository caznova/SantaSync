//! All names below the cache lease are single components. Keep the directory
//! that was checked open through the operation, including cleanup on error.
use crate::{Result, SsyncError};
#[cfg(unix)]
use rustix::{
    fs::{self, AtFlags, FileType, Mode, OFlags},
    io::Errno,
};
use ssync_format::Hash;
use std::{collections::HashMap, fs::File, io, io::Write};
#[cfg(windows)]
use ssync_win32 as w;

#[cfg(unix)]
impl From<Errno> for SsyncError {
    fn from(e: Errno) -> Self {
        io::Error::from(e).into()
    }
}

#[cfg(unix)]
pub(super) fn dir(parent: &File, name: &str, create: bool) -> Result<Option<File>> {
    let open = || {
        fs::openat(
            parent,
            name,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
    };
    match open() {
        Ok(f) => Ok(Some(f.into())),
        Err(Errno::NOENT) if create => {
            fs::mkdirat(parent, name, Mode::RWXU)?;
            // Order the new directory before using it. Publication finishes
            // with a full device flush on this same filesystem.
            fs::fsync(parent)?;
            Ok(Some(open()?.into()))
        }
        Err(Errno::NOENT) => Ok(None),
        Err(e) => Err(e.into()),
    }
}
pub(super) fn ensure(parent: &File, name: &str) -> Result<File> {
    dir(parent, name, true)?.ok_or_else(|| SsyncError::Io("directory vanished".into()))
}
#[cfg(unix)]
fn stat(parent: &File, name: &str) -> Result<Option<fs::Stat>> {
    match fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(s) if FileType::from_raw_mode(s.st_mode) == FileType::Symlink => {
            Err(SsyncError::Io("symbolic link in blob store".into()))
        }
        Ok(s) => Ok(Some(s)),
        Err(Errno::NOENT) => Ok(None),
        Err(e) => Err(e.into()),
    }
}
#[derive(Clone, PartialEq, Eq)]
pub(super) struct Stamp {
    pub(super) dev: u64,
    pub(super) ino: u64,
    pub(super) mtime: i64,
    pub(super) mns: i64,
    pub(super) ctime: i64,
    pub nsec: i64,
}
#[cfg(unix)]
impl Stamp {
    #[allow(clippy::unnecessary_cast)] // platform-specific stat field widths
    pub fn read(base: &File, name: &str) -> Result<Option<Self>> {
        let Some(s) = stat(base, name)? else {
            return Ok(None);
        };
        if FileType::from_raw_mode(s.st_mode) != FileType::Directory {
            return Err(SsyncError::Io("invalid blob shard".into()));
        }
        Ok(Some(Self {
            dev: s.st_dev as u64,
            ino: s.st_ino as u64,
            mtime: s.st_mtime as i64,
            mns: s.st_mtime_nsec as i64,
            ctime: s.st_ctime as i64,
            nsec: s.st_ctime_nsec as i64,
        }))
    }
}
#[cfg(unix)]
pub(super) fn size(shard: &File, name: &str) -> Result<Option<u64>> {
    stat(shard, name)?
        .map(|s| {
            if FileType::from_raw_mode(s.st_mode) == FileType::RegularFile {
                Ok(s.st_size as u64)
            } else {
                Err(SsyncError::Io("invalid blob entry".into()))
            }
        })
        .transpose()
}
#[cfg(unix)]
pub(super) fn inventory(
    shard: &File,
    prefix: &str,
    clear: bool,
    stop: &std::sync::atomic::AtomicBool,
) -> Result<HashMap<Hash, u64>> {
    let mut entries = HashMap::new();
    for e in fs::Dir::read_from(shard)? {
        crate::work::check(stop)?;
        let e = e?;
        if e.file_type() == FileType::Symlink {
            return Err(SsyncError::Io("symbolic link in shard".into()));
        }
        let Ok(name) = e.file_name().to_str() else {
            continue;
        };
        let mut id = [0; 32];
        if name.starts_with(prefix)
            && !name.bytes().any(|b| b.is_ascii_uppercase())
            && hex::decode_to_slice(name, &mut id).is_ok()
            && let Some(bytes) = size(shard, name)?
        {
            if clear {
                fs::unlinkat(shard, name, AtFlags::empty())?;
            } else {
                entries.insert(id, bytes);
            }
        }
    }
    Ok(entries)
}
#[cfg(unix)]
pub(super) fn remove_dir(parent: &File, name: &str) -> Result<()> {
    match fs::unlinkat(parent, name, AtFlags::REMOVEDIR) {
        Ok(()) | Err(Errno::NOTEMPTY | Errno::EXIST | Errno::NOENT) => Ok(()),
        Err(e) => Err(e.into()),
    }
}
#[cfg(unix)]
pub(super) fn unlink_entry(shard: &File, name: &str) -> Result<()> {
    Ok(fs::unlinkat(shard, name, AtFlags::empty())?)
}
#[cfg(unix)]
pub(super) fn unlink(shard: &File, name: &str) -> Result<()> {
    unlink_entry(shard, name)?;
    shard.sync_all()?;
    Ok(())
}
#[cfg(unix)]
pub(super) fn open(shard: &File, name: &str) -> Result<Option<File>> {
    match fs::openat(
        shard,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    ) {
        Ok(fd) => {
            let file = File::from(fd);
            if !file.metadata()?.is_file() {
                return Err(SsyncError::Io("invalid blob entry".into()));
            }
            Ok(Some(file))
        }
        Err(Errno::NOENT) => Ok(None),
        Err(e) => Err(e.into()),
    }
}
#[cfg(unix)]
pub(super) fn install(root: &File, shard: &File, name: &str, bytes: &[u8]) -> Result<()> {
    let tmp = format!(".ssync-part-{}", hex::encode(ssync_format::random_id()?));
    let mut file = File::from(fs::openat(
        root,
        tmp.as_str(),
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )?);
    let written = (|| -> Result<()> {
        file.write_all(bytes)?;
        fs::fsync(&file)?;
        #[cfg(test)]
        crate::tests::before_blob_install();
        #[cfg(any(target_vendor = "apple", target_os = "android", target_os = "linux"))]
        fs::renameat_with(root, tmp.as_str(), shard, name, fs::RenameFlags::NOREPLACE)?;
        #[cfg(not(any(target_vendor = "apple", target_os = "android", target_os = "linux")))]
        {
            fs::linkat(root, tmp.as_str(), shard, name, AtFlags::empty())?;
            fs::unlinkat(root, tmp.as_str(), AtFlags::empty())?;
        }
        #[cfg(test)]
        crate::tests::after_blob_install();
        Ok(())
    })();
    if written.is_err() {
        fs::unlinkat(root, tmp.as_str(), AtFlags::empty())?;
    }
    written
}

/// Directory fsync. Windows can't flush a directory handle (`AccessDenied`);
/// NTFS journals the metadata and callers flush regular files themselves.
pub(super) fn sync_dir(dir: &File) -> Result<()> {
    #[cfg(unix)]
    dir.sync_all()?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

#[cfg(windows)]
fn missing(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::NotFound
}
#[cfg(windows)]
pub(super) fn dir(parent: &File, name: &str, create: bool) -> Result<Option<File>> {
    match w::openat_dir_nofollow(parent, name) {
        Ok(f) => Ok(Some(f)),
        Err(e) if missing(&e) && create => {
            w::mkdirat_nofollow(parent, name)?;
            Ok(Some(w::openat_dir_nofollow(parent, name)?))
        }
        Err(e) if missing(&e) => Ok(None),
        Err(e) => Err(e.into()),
    }
}
#[cfg(windows)]
fn stat(parent: &File, name: &str) -> Result<Option<w::FileIdentity>> {
    match w::statat_nofollow(parent, name)? {
        Some(i) if i.is_reparse => Err(SsyncError::Io("symbolic link in blob store".into())),
        s => Ok(s),
    }
}
#[cfg(windows)]
impl Stamp {
    pub fn read(base: &File, name: &str) -> Result<Option<Self>> {
        let Some(s) = stat(base, name)? else {
            return Ok(None);
        };
        if !s.is_dir {
            return Err(SsyncError::Io("invalid blob shard".into()));
        }
        Ok(Some(Self {
            dev: s.dev,
            ino: s.ino,
            mtime: s.mtime_100ns,
            mns: 0,
            ctime: s.ctime_100ns,
            nsec: s.mtime_100ns.rem_euclid(10_000_000) * 100,
        }))
    }
}
#[cfg(windows)]
pub(super) fn size(shard: &File, name: &str) -> Result<Option<u64>> {
    stat(shard, name)?
        .map(|s| {
            if s.is_file {
                Ok(s.size)
            } else {
                Err(SsyncError::Io("invalid blob entry".into()))
            }
        })
        .transpose()
}
#[cfg(windows)]
pub(super) fn inventory(
    shard: &File,
    prefix: &str,
    clear: bool,
    stop: &std::sync::atomic::AtomicBool,
) -> Result<HashMap<Hash, u64>> {
    let mut entries = HashMap::new();
    for entry in w::read_dir_meta_nofollow(shard)? {
        crate::work::check(stop)?;
        if entry.is_reparse {
            return Err(SsyncError::Io("symbolic link in shard".into()));
        }
        let Some(name) = entry.name.to_str() else {
            continue;
        };
        let mut id = [0; 32];
        if name.starts_with(prefix)
            && !name.bytes().any(|b| b.is_ascii_uppercase())
            && hex::decode_to_slice(name, &mut id).is_ok()
        {
            if !entry.is_file {
                return Err(SsyncError::Io("invalid blob entry".into()));
            }
            if clear {
                w::unlinkat_file(shard, name)?;
            } else {
                entries.insert(id, entry.size);
            }
        }
    }
    Ok(entries)
}
#[cfg(windows)]
pub(super) fn remove_dir(parent: &File, name: &str) -> Result<()> {
    match w::rmdir_at(parent, name) {
        Ok(()) => Ok(()),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound
                    | io::ErrorKind::DirectoryNotEmpty
                    | io::ErrorKind::AlreadyExists
            ) =>
        {
            Ok(())
        }
        Err(e) => Err(e.into()),
    }
}
#[cfg(windows)]
pub(super) fn unlink_entry(shard: &File, name: &str) -> Result<()> {
    Ok(w::unlinkat_file(shard, name)?)
}
#[cfg(windows)]
pub(super) fn unlink(shard: &File, name: &str) -> Result<()> {
    unlink_entry(shard, name)?;
    sync_dir(shard)
}
#[cfg(windows)]
pub(super) fn open(shard: &File, name: &str) -> Result<Option<File>> {
    match w::openat_file_nofollow_ro(shard, name) {
        Ok(f) => Ok(Some(f)),
        Err(e) if missing(&e) => Ok(None),
        Err(e) if e.kind() == io::ErrorKind::InvalidInput => {
            Err(SsyncError::Io("invalid blob entry".into()))
        }
        Err(e) => Err(e.into()),
    }
}
#[cfg(windows)]
pub(super) fn install(root: &File, shard: &File, name: &str, bytes: &[u8]) -> Result<()> {
    let tmp = format!(".ssync-part-{}", hex::encode(ssync_format::random_id()?));
    let mut file = w::create_new_at_nofollow(root, &tmp)?;
    let written = (|| -> Result<()> {
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        #[cfg(test)]
        crate::tests::before_blob_install();
        w::rename_noreplace_at(root, &tmp, shard, name)?;
        #[cfg(test)]
        crate::tests::after_blob_install();
        Ok(())
    })();
    if written.is_err() {
        match w::unlinkat_file(root, &tmp) {
            Err(e) if !missing(&e) => return Err(e.into()),
            _ => {}
        }
    }
    written
}
