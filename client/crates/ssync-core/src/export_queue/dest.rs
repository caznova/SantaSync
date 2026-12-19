//! Version-bound verified destinations (CLIENT_API §7.1 export half).
//!
//! The destination directory's identity (device, inode) is pinned at enqueue and
//! lives encrypted in the job row. Every later open resolves the path one
//! component at a time with `O_NOFOLLOW` (a link is read and walked, never
//! followed by the kernel; bounded), refuses any directory inside vault storage
//! and compares the final identity with the pinned one. Staging files and
//! directories are created and reopened only through `openat` relative to a
//! verified parent, and a staged object whose identity differs from the journal
//! is never written to. A name without a journaled identity is taken exclusively
//! and an occupied one is left alone. Publication renames without replacement.
use crate::{Result, SsyncError, Unlocked, export};
#[cfg(unix)]
use rustix::fs::{
    AtFlags, Mode, OFlags, RenameFlags, mkdirat, openat, renameat_with, statat, unlinkat,
};
use std::fs::File;
use std::io;
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

type DirId = (u64, u64);

pub(super) fn changed() -> SsyncError {
    SsyncError::Io("export destination changed".into())
}
fn staging_changed() -> SsyncError {
    SsyncError::Io("export staging file replaced".into())
}
pub(super) fn exists() -> SsyncError {
    SsyncError::Conflict("destination already exists".into())
}

/// The two directories nobody may export into: vault storage and its cache.
pub(super) fn forbidden(g: &Unlocked<'_>) -> Result<[DirId; 2]> {
    Ok([
        export::identity(&g.0.locks[0].dir)?,
        export::identity(&g.cache_fd)?,
    ])
}

/// Resolves an existing directory the user chose. Links are resolved one
/// component at a time so a kernel-followed link cannot cross vault storage.
#[cfg(unix)]
pub(super) fn open(path: &Path, roots: &[DirId; 2]) -> Result<File> {
    if path.as_os_str().is_empty() {
        return Err(SsyncError::InvalidArgument("empty destination".into()));
    }
    let start = export::open_root(if path.is_absolute() { "/" } else { "." })?;
    if path.is_relative() {
        export::check_parent(&start, roots)?;
    }
    let dir = export::walk(start, path, roots, &mut 0)?;
    let dir = export::reopen(&dir)?;
    export::check_parent(&dir, roots)?;
    Ok(dir)
}

/// Resolves the destination again and refuses one that is no longer the pinned
/// directory (compared by device and inode).
pub(super) fn reopen(path: &Path, pinned: DirId, roots: &[DirId; 2]) -> Result<File> {
    let dir = open(path, roots)?;
    if export::identity(&dir)? != pinned {
        return Err(changed());
    }
    Ok(dir)
}

#[cfg(unix)]
fn id_of(file: &File) -> Result<DirId> {
    // Same device/inode spelling as `export::identity`, which pinned the roots.
    use std::os::unix::fs::MetadataExt;
    let m = file.metadata()?;
    Ok((m.dev(), m.ino()))
}

#[cfg(unix)]
fn dir_flags() -> OFlags {
    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC
}

/// Creates `name` inside the verified `parent` as a new directory, durable
/// with its parent, and opens it. An occupied name is never adopted, even if
/// random: `None`, and nothing is touched.
#[cfg(unix)]
pub(super) fn create_dir(parent: &File, name: &str) -> Result<Option<(File, DirId)>> {
    match mkdirat(parent, name, Mode::RUSR | Mode::WUSR | Mode::XUSR) {
        Ok(()) => {}
        Err(rustix::io::Errno::EXIST) => return Ok(None),
        Err(e) => return Err(io::Error::from(e).into()),
    }
    parent.sync_all()?;
    let file =
        File::from(openat(parent, name, dir_flags(), Mode::empty()).map_err(io::Error::from)?);
    let id = id_of(&file)?;
    Ok(Some((file, id)))
}

/// Opens `name` inside the verified `parent` as a directory, creating it when
/// it does not exist. An existing directory must match a recorded identity; a
/// created one is reported so the caller journals its identity.
#[cfg(unix)]
pub(super) fn open_dir(
    parent: &File,
    name: &str,
    pinned: Option<DirId>,
) -> Result<(File, bool, DirId)> {
    match openat(parent, name, dir_flags(), Mode::empty()) {
        Ok(fd) => {
            let file = File::from(fd);
            let id = id_of(&file)?;
            if pinned.is_some_and(|p| p != id) {
                return Err(changed());
            }
            Ok((file, false, id))
        }
        Err(rustix::io::Errno::NOENT) => {
            let (file, id) = create_dir(parent, name)?
                .ok_or_else(|| io::Error::from(rustix::io::Errno::EXIST))?;
            Ok((file, true, id))
        }
        Err(e) => Err(io::Error::from(e).into()),
    }
}

/// Device and inode numbers keep their native widths per platform.
#[cfg(unix)]
fn wide(n: impl TryInto<u64>) -> u64 {
    n.try_into().unwrap_or(u64::MAX)
}

/// What `name` names in a directory, read without following it.
pub(super) struct Found {
    pub id: DirId,
    pub size: u64,
    pub file: bool,
    pub dir: bool,
}

/// Identity, size and type of whatever `name` names in `dir`, without following it.
#[cfg(unix)]
pub(super) fn stat_at(dir: &File, name: &str) -> Result<Option<Found>> {
    match statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(s) => {
            let kind = rustix::fs::FileType::from_raw_mode(s.st_mode);
            Ok(Some(Found {
                id: (wide(s.st_dev), wide(s.st_ino)),
                size: wide(s.st_size),
                file: kind == rustix::fs::FileType::RegularFile,
                dir: kind == rustix::fs::FileType::Directory,
            }))
        }
        Err(rustix::io::Errno::NOENT) => Ok(None),
        Err(e) => Err(io::Error::from(e).into()),
    }
}

/// Opens `name` inside `parent` as a directory only if it exists and is the
/// pinned one. Never creates anything; anything else is `None` (left alone).
#[cfg(unix)]
pub(super) fn open_owned_dir(parent: &File, name: &str, pinned: DirId) -> Result<Option<File>> {
    match openat(parent, name, dir_flags(), Mode::empty()) {
        Ok(fd) => {
            let file = File::from(fd);
            Ok((id_of(&file)? == pinned).then_some(file))
        }
        Err(rustix::io::Errno::NOENT | rustix::io::Errno::NOTDIR | rustix::io::Errno::LOOP) => {
            Ok(None)
        }
        Err(e) => Err(io::Error::from(e).into()),
    }
}

/// Reopens a staging file only by its journaled identity.
#[cfg(unix)]
pub(super) fn open_staged(parent: &File, name: &str, pinned: DirId) -> Result<Option<File>> {
    let flags = OFlags::RDWR | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
    match openat(parent, name, flags, Mode::empty()) {
        Ok(fd) => {
            let file = File::from(fd);
            if !file.metadata()?.is_file() || id_of(&file)? != pinned {
                return Err(staging_changed());
            }
            Ok(Some(file))
        }
        Err(rustix::io::Errno::NOENT) => Ok(None),
        Err(e) => Err(io::Error::from(e).into()),
    }
}

/// An unpinned name may be occupied by someone else's file, even if random.
#[cfg(unix)]
pub(super) fn create_staged(parent: &File, name: &str) -> Result<Option<File>> {
    let flags = OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    match openat(parent, name, flags, Mode::RUSR | Mode::WUSR) {
        Ok(fd) => Ok(Some(File::from(fd))),
        Err(rustix::io::Errno::EXIST) => Ok(None),
        Err(e) => Err(io::Error::from(e).into()),
    }
}

/// Moves `from` to `to` inside `dir` without replacing anything, then makes
/// the rename durable.
#[cfg(unix)]
pub(super) fn publish_at(dir: &File, from: &str, to: &str) -> Result<()> {
    match renameat_with(dir, from, dir, to, RenameFlags::NOREPLACE) {
        Ok(()) => {}
        Err(rustix::io::Errno::EXIST | rustix::io::Errno::NOTEMPTY) => return Err(exists()),
        Err(e) => return Err(io::Error::from(e).into()),
    }
    dir.sync_all()?;
    Ok(())
}

/// Removes `name` from `dir` only if it is the object this job created.
#[cfg(unix)]
pub(super) fn remove_owned(dir: &File, name: &str, id: DirId, directory: bool) -> Result<bool> {
    let flags = OFlags::RDONLY
        | OFlags::NOFOLLOW
        | OFlags::CLOEXEC
        | if directory {
            OFlags::DIRECTORY
        } else {
            OFlags::empty()
        };
    let file = match openat(dir, name, flags, Mode::empty()) {
        Ok(fd) => File::from(fd),
        Err(rustix::io::Errno::NOENT) => return Ok(false),
        Err(e) => return Err(io::Error::from(e).into()),
    };
    if id_of(&file)? != id {
        return Ok(false);
    }
    let at = if directory {
        AtFlags::REMOVEDIR
    } else {
        AtFlags::empty()
    };
    unlinkat(dir, name, at).map_err(io::Error::from)?;
    dir.sync_all()?;
    Ok(true)
}

/// Unlinks `name` from `dir` without following it; a directory is removed
/// only with `directory` and only when empty.
#[cfg(unix)]
pub(super) fn remove_at(dir: &File, name: &str, directory: bool) -> Result<()> {
    let at = if directory {
        AtFlags::REMOVEDIR
    } else {
        AtFlags::empty()
    };
    match unlinkat(dir, name, at) {
        Ok(()) => Ok(()),
        Err(rustix::io::Errno::NOENT) => Ok(()),
        Err(e) => Err(io::Error::from(e).into()),
    }
}

/// Recursively removes everything inside `dir`, which the caller verified by
/// identity as this job's staging directory. Links are unlinked, not followed.
#[cfg(unix)]
pub(super) fn remove_tree(dir: &File) -> Result<()> {
    for entry in rustix::fs::Dir::read_from(dir).map_err(io::Error::from)? {
        let entry = entry.map_err(io::Error::from)?;
        let name = std::ffi::OsStr::from_bytes(entry.file_name().to_bytes());
        let Some(name) = name.to_str() else {
            return Err(staging_changed());
        };
        // Raw directory reads include "." and "..".
        if matches!(name, "." | "..") {
            continue;
        }
        let kind = entry.file_type();
        if kind == rustix::fs::FileType::Directory {
            let child = openat(dir, name, dir_flags(), Mode::empty()).map_err(io::Error::from)?;
            remove_tree(&File::from(child))?;
            unlinkat(dir, name, AtFlags::REMOVEDIR).map_err(io::Error::from)?;
        } else {
            unlinkat(dir, name, AtFlags::empty()).map_err(io::Error::from)?;
        }
    }
    dir.sync_all()?;
    Ok(())
}

#[cfg(windows)]
use ssync_win32 as w;

#[cfg(windows)]
fn missing(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::NotFound
}
#[cfg(windows)]
fn id_of(file: &File) -> Result<DirId> {
    export::identity(file)
}
/// Resolves an existing directory the user chose, refusing links and vault roots.
#[cfg(windows)]
pub(super) fn open(path: &Path, roots: &[DirId; 2]) -> Result<File> {
    if path.as_os_str().is_empty() {
        return Err(SsyncError::InvalidArgument("empty destination".into()));
    }
    export::walk_windows(path, roots)
}
#[cfg(windows)]
pub(super) fn create_dir(parent: &File, name: &str) -> Result<Option<(File, DirId)>> {
    match w::mkdirat_nofollow(parent, name) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    let file = w::openat_dir_nofollow(parent, name)?;
    let id = id_of(&file)?;
    Ok(Some((file, id)))
}
#[cfg(windows)]
pub(super) fn open_dir(
    parent: &File,
    name: &str,
    pinned: Option<DirId>,
) -> Result<(File, bool, DirId)> {
    match w::openat_dir_nofollow(parent, name) {
        Ok(file) => {
            let id = id_of(&file)?;
            if pinned.is_some_and(|p| p != id) {
                return Err(changed());
            }
            Ok((file, false, id))
        }
        Err(e) if missing(&e) => {
            let (file, id) = create_dir(parent, name)?.ok_or_else(exists)?;
            Ok((file, true, id))
        }
        Err(e) => Err(e.into()),
    }
}
#[cfg(windows)]
pub(super) fn stat_at(dir: &File, name: &str) -> Result<Option<Found>> {
    Ok(w::statat_nofollow(dir, name)?.map(|s| Found {
        id: (s.dev, s.ino),
        size: s.size,
        file: s.is_file,
        dir: s.is_dir && !s.is_reparse,
    }))
}
#[cfg(windows)]
pub(super) fn open_owned_dir(parent: &File, name: &str, pinned: DirId) -> Result<Option<File>> {
    match w::openat_dir_nofollow(parent, name) {
        Ok(file) => Ok((id_of(&file)? == pinned).then_some(file)),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory | io::ErrorKind::InvalidInput
            ) =>
        {
            Ok(None)
        }
        Err(e) => Err(e.into()),
    }
}
#[cfg(windows)]
pub(super) fn open_staged(parent: &File, name: &str, pinned: DirId) -> Result<Option<File>> {
    let path = w::handle_path(parent)?;
    w::check_name(name)?;
    match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path.join(name))
    {
        Ok(file) => {
            let i = w::file_info(&file)?;
            if !i.is_file || (i.dev, i.ino) != pinned {
                return Err(staging_changed());
            }
            Ok(Some(file))
        }
        Err(e) if missing(&e) => Ok(None),
        Err(e) => Err(e.into()),
    }
}
#[cfg(windows)]
pub(super) fn create_staged(parent: &File, name: &str) -> Result<Option<File>> {
    match w::create_new_at_nofollow(parent, name) {
        Ok(f) => Ok(Some(f)),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(None),
        Err(e) => Err(e.into()),
    }
}
#[cfg(windows)]
pub(super) fn publish_at(dir: &File, from: &str, to: &str) -> Result<()> {
    match w::rename_noreplace_at(dir, from, dir, to) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Err(exists()),
        Err(e) => Err(e.into()),
    }
}
#[cfg(windows)]
pub(super) fn remove_owned(dir: &File, name: &str, id: DirId, directory: bool) -> Result<bool> {
    match w::statat_nofollow(dir, name)? {
        Some(s) if !s.is_reparse && s.is_dir == directory && (s.dev, s.ino) == id => {}
        _ => return Ok(false),
    }
    remove_at(dir, name, directory)?;
    Ok(true)
}
#[cfg(windows)]
pub(super) fn remove_at(dir: &File, name: &str, directory: bool) -> Result<()> {
    let r = if directory {
        w::rmdir_at(dir, name)
    } else {
        w::unlinkat_file(dir, name)
    };
    match r {
        Err(e) if !missing(&e) => Err(e.into()),
        _ => Ok(()),
    }
}
#[cfg(windows)]
pub(super) fn remove_tree(dir: &File) -> Result<()> {
    for (name, kind) in w::read_dir_nofollow(dir)? {
        let Some(name) = name.to_str() else {
            return Err(staging_changed());
        };
        if kind.is_dir() && !kind.is_symlink() {
            remove_tree(&w::openat_dir_nofollow(dir, name)?)?;
            w::rmdir_at(dir, name)?;
        } else if kind.is_dir() {
            w::rmdir_at(dir, name)?;
        } else {
            w::unlinkat_file(dir, name)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod descriptor_tests {
    use super::*;
    #[cfg(any(target_os = "linux", target_os = "android"))]
    use crate::export::search_only;

    fn unrelated_roots() -> (tempfile::TempDir, [DirId; 2]) {
        let t = tempfile::tempdir().unwrap();
        let id = export::identity(&File::open(t.path()).unwrap()).unwrap();
        (t, [id; 2])
    }

    fn exercise(dir: &File) {
        let (staged, _) = create_dir(dir, "stage").unwrap().unwrap();
        create_staged(&staged, "f").unwrap().unwrap();
        create_staged(dir, "tmp").unwrap().unwrap();
        publish_at(dir, "tmp", "final").unwrap();
        remove_tree(&staged).unwrap();
        remove_at(dir, "stage", true).unwrap();
        let id = stat_at(dir, "final").unwrap().unwrap().id;
        assert!(remove_owned(dir, "final", id, false).unwrap());
    }

    #[test]
    fn opened_destination_supports_durable_operations() {
        let (_r, roots) = unrelated_roots();
        let t = tempfile::tempdir().unwrap();
        let dir = open(t.path(), &roots).unwrap();
        rustix::fs::fsync(&dir).unwrap();
        exercise(&dir);
        exercise(&reopen(t.path(), export::identity(&dir).unwrap(), &roots).unwrap());
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn destination_below_search_only_ancestor() {
        let Some(tree) = search_only::Tree::new() else {
            return;
        };
        let (_r, roots) = unrelated_roots();
        let dir = open(&tree.dest, &roots).unwrap();
        let pinned = export::identity(&dir).unwrap();
        exercise(&dir);
        let again = reopen(&tree.dest, pinned, &roots).unwrap();
        assert_eq!(export::identity(&again).unwrap(), pinned);
        exercise(&again);
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn search_only_ancestor_keeps_root_refusal_and_identity_pin() {
        let Some(tree) = search_only::Tree::new() else {
            return;
        };
        let vault = [export::identity(&File::open(&tree.dest).unwrap()).unwrap(); 2];
        assert!(matches!(
            open(&tree.dest, &vault),
            Err(SsyncError::InvalidArgument(_))
        ));
        std::os::unix::fs::symlink(&tree.dest, tree.path().join("link")).unwrap();
        assert!(matches!(
            open(&tree.path().join("link"), &vault),
            Err(SsyncError::InvalidArgument(_))
        ));
        let (_r, roots) = unrelated_roots();
        let pinned = export::identity(&open(&tree.dest, &roots).unwrap()).unwrap();
        let swapped = tree.path().join("other");
        std::fs::create_dir(&swapped).unwrap();
        assert!(matches!(
            reopen(&swapped, pinned, &roots),
            Err(SsyncError::Io(_))
        ));
    }

    #[test]
    fn link_destination_resolves_to_target_identity() {
        let (_r, roots) = unrelated_roots();
        let t = tempfile::tempdir().unwrap();
        let real = t.path().join("real");
        std::fs::create_dir(&real).unwrap();
        std::os::unix::fs::symlink("real", t.path().join("via")).unwrap();
        let real_id = export::identity(&File::open(&real).unwrap()).unwrap();
        let dir = reopen(&t.path().join("via"), real_id, &roots).unwrap();
        exercise(&dir);
        assert!(
            std::fs::read_dir(t.path().join("via"))
                .unwrap()
                .next()
                .is_none()
        );
    }
}
