use crate::{Result, SsyncError};
#[cfg(unix)]
use std::fs;
use std::{fs::File, io, path::Path};

// Android keeps every directory above an app's own traverse-only for it (/ is
// 751, /data and /data/user 771, /data/user/0 711): a walk opens each one
// without read permission. Such a descriptor resolves names but rejects
// directory reads and fsync with EBADF, so a directory that is kept is reopened
// in place. O_RDONLY is the fallback where O_PATH does not exist (Apple hosts).
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(super) fn dir_open_flags() -> rustix::fs::OFlags {
    rustix::fs::OFlags::PATH
}
#[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
pub(super) fn dir_open_flags() -> rustix::fs::OFlags {
    rustix::fs::OFlags::RDONLY
}

/// `/` or `.`: where a walk starts.
#[cfg(unix)]
pub(super) fn open_root(path: &str) -> Result<File> {
    use rustix::fs::{Mode, OFlags, open};
    open(
        path,
        dir_open_flags() | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map(File::from)
    .map_err(|e| io::Error::from(e).into())
}

/// The same directory, opened so that it can be read and synced. `.` cannot
/// leave it, and the identity is the one the walk checked.
#[cfg(unix)]
pub(super) fn reopen(dir: &File) -> Result<File> {
    use rustix::fs::{Mode, OFlags, openat};
    openat(
        dir,
        ".",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map(File::from)
    .map_err(|e| io::Error::from(e).into())
}

pub(super) struct Destination {
    parent: File,
    #[cfg(any(unix, windows))]
    name: std::ffi::OsString,
    file: File,
    #[cfg(unix)]
    path: std::path::PathBuf,
    roots: [DirId; 2],
}

#[cfg(all(test, unix))]
#[test]
fn forbidden_directory_takes_precedence_over_later_missing_component() {
    use std::os::unix::fs::symlink;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("private");
    fs::create_dir(&root).unwrap();
    // Exercise resolution only: the destination's parent does not exist.
    symlink("private/..", tmp.path().join("via")).unwrap();
    let roots = [identity(&File::open(root.as_path()).unwrap()).unwrap(); 2];
    for target in [root.join("../missing"), tmp.path().join("via/missing")] {
        assert!(matches!(
            Destination::create(&target.join("unused"), roots),
            Err(SsyncError::InvalidArgument(_))
        ));
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "android")))]
pub(super) mod search_only {
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};

    /// `<tmp>/anc/dest`, with `anc` search-only (0111) like Android's
    /// /data/user/0 is for an app. Restores `anc` on drop so cleanup works.
    pub(crate) struct Tree {
        pub tmp: tempfile::TempDir,
        pub anc: PathBuf,
        pub dest: PathBuf,
    }
    impl Tree {
        /// `None` when the caller bypasses permissions (root), where a
        /// search-only directory cannot be demonstrated.
        pub(crate) fn new() -> Option<Self> {
            let tmp = tempfile::tempdir().unwrap();
            let anc = tmp.path().join("anc");
            let dest = anc.join("dest");
            std::fs::create_dir_all(&dest).unwrap();
            std::fs::set_permissions(&anc, std::fs::Permissions::from_mode(0o111)).unwrap();
            let tree = Self { tmp, anc, dest };
            match std::fs::read_dir(&tree.anc) {
                Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => Some(tree),
                _ => {
                    eprintln!("SKIP: search-only directory is readable (privileged caller)");
                    None
                }
            }
        }
        pub(crate) fn path(&self) -> &Path {
            self.tmp.path()
        }
    }
    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(&self.anc, std::fs::Permissions::from_mode(0o755));
        }
    }
}

#[cfg(all(test, unix))]
mod descriptor_tests {
    use super::*;
    use std::os::unix::fs::{MetadataExt, symlink};

    fn unrelated_roots() -> (tempfile::TempDir, [DirId; 2]) {
        let t = tempfile::tempdir().unwrap();
        let id = identity(&File::open(t.path()).unwrap()).unwrap();
        (t, [id; 2])
    }

    // Observed on Android: export enqueue failed with EBADF once walk used
    // O_PATH, because the walked descriptor was then fsynced.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn walked_o_path_descriptor_cannot_be_synced() {
        let (_r, roots) = unrelated_roots();
        let t = tempfile::tempdir().unwrap();
        let walked = walk(File::open("/").unwrap(), t.path(), &roots, &mut 0).unwrap();
        let flags = rustix::fs::fcntl_getfl(&walked).unwrap();
        assert!(
            flags.contains(rustix::fs::OFlags::PATH),
            "walk must not need read permission"
        );
        assert_eq!(rustix::fs::fsync(&walked), Err(rustix::io::Errno::BADF));
    }

    #[test]
    fn destination_parent_is_syncable_and_finish_syncs() {
        let (_r, roots) = unrelated_roots();
        let t = tempfile::tempdir().unwrap();
        let out = t.path().join("out");
        let mut d = Destination::create(&out, roots).unwrap();
        #[cfg(any(target_os = "linux", target_os = "android"))]
        assert!(
            !rustix::fs::fcntl_getfl(&d.parent)
                .unwrap()
                .contains(rustix::fs::OFlags::PATH)
        );
        rustix::fs::fsync(&d.parent).unwrap();
        assert_eq!(
            identity(&d.parent).unwrap(),
            identity(&File::open(t.path()).unwrap()).unwrap()
        );
        io::Write::write_all(d.file(), b"plain").unwrap();
        d.finish(Ok(())).unwrap();
        assert_eq!(fs::read(&out).unwrap(), b"plain");
    }

    #[test]
    fn failed_export_removes_output_through_parent() {
        let (_r, roots) = unrelated_roots();
        let t = tempfile::tempdir().unwrap();
        let out = t.path().join("out");
        let d = Destination::create(&out, roots).unwrap();
        // Moved away: removal has to read the held parent directory.
        fs::rename(&out, t.path().join("moved")).unwrap();
        assert!(d.finish(Err(SsyncError::Io("x".into()))).is_err());
        assert!(fs::read_dir(t.path()).unwrap().next().is_none());
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn export_below_search_only_ancestor() {
        let Some(tree) = search_only::Tree::new() else {
            return;
        };
        let (_r, roots) = unrelated_roots();
        let out = tree.dest.join("out");
        let mut d = Destination::create(&out, roots).unwrap();
        io::Write::write_all(d.file(), b"plain").unwrap();
        d.finish(Ok(())).unwrap();
        assert_eq!(fs::read(&out).unwrap(), b"plain");
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn search_only_ancestor_does_not_hide_vault_root() {
        let Some(tree) = search_only::Tree::new() else {
            return;
        };
        let roots = [identity(&File::open(&tree.dest).unwrap()).unwrap(); 2];
        symlink(&tree.dest, tree.path().join("link")).unwrap();
        for p in [tree.dest.join("out"), tree.path().join("link/out")] {
            assert!(matches!(
                Destination::create(&p, roots),
                Err(SsyncError::InvalidArgument(_))
            ));
            assert!(!tree.dest.join("out").exists());
        }
    }

    #[test]
    fn final_name_link_is_not_followed() {
        let (_r, roots) = unrelated_roots();
        let t = tempfile::tempdir().unwrap();
        let victim = t.path().join("victim");
        symlink(&victim, t.path().join("out")).unwrap();
        assert!(matches!(
            Destination::create(&t.path().join("out"), roots),
            Err(SsyncError::InvalidArgument(_))
        ));
        assert!(fs::symlink_metadata(&victim).is_err());
    }

    #[test]
    fn linked_parent_resolves_to_its_target_identity() {
        let (_r, roots) = unrelated_roots();
        let t = tempfile::tempdir().unwrap();
        let real = t.path().join("real");
        fs::create_dir(&real).unwrap();
        symlink("real", t.path().join("via")).unwrap();
        let d = Destination::create(&t.path().join("via/out"), roots).unwrap();
        let m = fs::metadata(&real).unwrap();
        assert_eq!(identity(&d.parent).unwrap(), (m.dev(), m.ino()));
        d.finish(Ok(())).unwrap();
        assert!(real.join("out").is_file());
    }
}

/// The held parent is (now) a vault root.
#[cfg(windows)]
fn roots_hold(parent: &File, roots: &[DirId; 2]) -> Result<bool> {
    Ok(roots.contains(&identity(parent)?))
}

fn inside() -> SsyncError {
    SsyncError::InvalidArgument("destination inside vault storage".into())
}

pub(super) type DirId = (u64, u64);

#[cfg(windows)]
pub(super) fn identity(dir: &File) -> Result<DirId> {
    let i = ssync_win32::file_info(dir)?;
    Ok((i.dev, i.ino))
}

#[cfg(windows)]
fn component(name: &std::ffi::OsStr) -> Result<&str> {
    name.to_str()
        .ok_or_else(|| SsyncError::InvalidArgument("destination path is not Unicode".into()))
}

/// Windows walk: absolutize lexically (`C:\`, `\\server\share\`), then open
/// each component without following reparse points, refusing vault roots.
// ponytail: links and junctions are refused rather than resolved one
// component at a time as on Unix. Resolve via reparse data if users need it.
#[cfg(windows)]
pub(super) fn walk_windows(dir: &Path, roots: &[DirId; 2]) -> Result<File> {
    use std::path::{Component, PathBuf};
    let abs = std::path::absolute(dir)?;
    let mut base = PathBuf::new();
    let mut cur: Option<File> = None;
    for part in abs.components() {
        let next = match part {
            Component::Prefix(_) => {
                base.push(part);
                continue;
            }
            Component::RootDir => {
                base.push(part);
                ssync_win32::open_dir_nofollow(&base)?
            }
            Component::CurDir => continue,
            Component::ParentDir => {
                return Err(SsyncError::InvalidArgument("destination path".into()));
            }
            Component::Normal(name) => {
                let parent = cur
                    .as_ref()
                    .ok_or_else(|| SsyncError::InvalidArgument("destination path".into()))?;
                ssync_win32::openat_dir_nofollow(parent, component(name)?)?
            }
        };
        if roots.contains(&identity(&next)?) {
            return Err(inside());
        }
        cur = Some(next);
    }
    cur.ok_or_else(|| SsyncError::InvalidArgument("destination path".into()))
}

#[cfg(unix)]
pub(super) fn identity(dir: &File) -> Result<DirId> {
    use std::os::unix::fs::MetadataExt;
    let m = dir.metadata()?;
    Ok((m.dev(), m.ino()))
}

#[cfg(unix)]
pub(super) fn check_parent(parent: &File, forbidden: &[DirId; 2]) -> Result<()> {
    use rustix::fs::{Mode, OFlags, openat};
    let mut dir = parent.try_clone()?;
    loop {
        let id = identity(&dir)?;
        if forbidden.contains(&id) {
            return Err(inside());
        }
        let up: File = openat(
            &dir,
            "..",
            dir_open_flags() | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(io::Error::from)?
        .into();
        if identity(&up)? == id {
            return Ok(());
        }
        dir = up;
    }
}

// Follow links outside the roots, but interpret their contents one component
// at a time too. A single kernel-followed link may traverse a root and leave it.
#[cfg(unix)]
pub(super) fn walk(
    mut dir: File,
    path: &Path,
    roots: &[DirId; 2],
    links: &mut usize,
) -> Result<File> {
    use rustix::fs::{Mode, OFlags, openat, readlinkat};
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt, path::Component};
    for part in path.components() {
        dir = match part {
            Component::RootDir => open_root("/")?,
            Component::CurDir => continue,
            Component::Prefix(_) => return Err(SsyncError::InvalidArgument("path prefix".into())),
            other => {
                let name = other.as_os_str();
                let flags =
                    dir_open_flags() | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW;
                match openat(&dir, name, flags, Mode::empty()) {
                    Ok(fd) => fd.into(),
                    Err(e @ (rustix::io::Errno::LOOP | rustix::io::Errno::NOTDIR)) => {
                        let target =
                            readlinkat(&dir, name, Vec::new()).map_err(|_| io::Error::from(e))?;
                        *links += 1;
                        if *links > 40 {
                            return Err(io::Error::from(rustix::io::Errno::LOOP).into());
                        }
                        walk(
                            dir,
                            Path::new(OsStr::from_bytes(target.as_bytes())),
                            roots,
                            links,
                        )?
                    }
                    Err(e) => return Err(e.into()),
                }
            }
        };
        if roots.contains(&identity(&dir)?) {
            return Err(inside());
        }
    }
    Ok(dir)
}

impl Destination {
    pub(super) fn create(dest: &Path, roots: [DirId; 2]) -> Result<Self> {
        // Path::file_name strips trailing separators and `/.`. Don't turn a
        // directory spelling into a plaintext file the caller didn't name.
        let spelling = dest.as_os_str().as_encoded_bytes();
        if spelling.ends_with(b"/") || spelling.ends_with(b"/.") {
            return Err(SsyncError::InvalidArgument("destination file name".into()));
        }
        let name = dest
            .file_name()
            .ok_or_else(|| SsyncError::InvalidArgument("destination file name".into()))?;
        let dir = dest
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        #[cfg(unix)]
        let parent = {
            let start = open_root(if dir.is_absolute() { "/" } else { "." })?;
            if dir.is_relative() {
                check_parent(&start, &roots)?;
            }
            let parent = walk(start, dir, &roots, &mut 0)?;
            let parent = reopen(&parent)?;
            check_parent(&parent, &roots)?;
            parent
        };
        #[cfg(windows)]
        let parent = walk_windows(dir, &roots)?;
        #[cfg(unix)]
        let opened = {
            use rustix::fs::{Mode, OFlags, openat};
            openat(
                &parent,
                name,
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::RUSR | Mode::WUSR,
            )
            .map(File::from)
            .map_err(io::Error::from)
        };
        #[cfg(windows)]
        let opened = ssync_win32::create_new_at_nofollow(&parent, component(name)?);
        let file = opened.map_err(|e| match e.kind() {
            io::ErrorKind::AlreadyExists => {
                SsyncError::InvalidArgument("destination already exists".into())
            }
            _ => e.into(),
        })?;
        Ok(Self {
            parent,
            file,
            #[cfg(any(unix, windows))]
            name: name.to_owned(),
            #[cfg(unix)]
            path: dest.to_owned(),
            roots,
        })
    }
    pub(super) fn file(&mut self) -> &mut File {
        &mut self.file
    }
    #[cfg(unix)]
    fn check_name(&self) -> Result<()> {
        use std::os::unix::fs::MetadataExt;
        check_parent(&self.parent, &self.roots)?;
        let same = |a: fs::Metadata, b: fs::Metadata| a.dev() == b.dev() && a.ino() == b.ino();
        let parent = self
            .path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        if !same(self.parent.metadata()?, parent.metadata()?)
            || !same(self.file.metadata()?, fs::symlink_metadata(&self.path)?)
        {
            return Err(SsyncError::Io("export destination changed".into()));
        }
        Ok(())
    }
    #[cfg(windows)]
    fn check_name(&self) -> Result<()> {
        let now = ssync_win32::statat_nofollow(&self.parent, component(&self.name)?)?;
        let held = ssync_win32::file_info(&self.file)?;
        if roots_hold(&self.parent, &self.roots)?
            || !now.is_some_and(|n| !n.is_reparse && (n.dev, n.ino) == (held.dev, held.ino))
        {
            return Err(SsyncError::Io("export destination changed".into()));
        }
        Ok(())
    }
    #[cfg(windows)]
    fn remove_created(&self) -> Result<()> {
        // Erase even if the output was moved out of the held directory.
        self.file.set_len(0)?;
        let held = ssync_win32::file_info(&self.file)?;
        let remove = |name: &str| -> Result<bool> {
            match ssync_win32::statat_nofollow(&self.parent, name)? {
                Some(s) if !s.is_reparse && (s.dev, s.ino) == (held.dev, held.ino) => {
                    ssync_win32::unlinkat_file(&self.parent, name)?;
                    Ok(true)
                }
                _ => Ok(false),
            }
        };
        if !remove(component(&self.name)?)? {
            for (name, _) in ssync_win32::read_dir_nofollow(&self.parent)? {
                if let Some(name) = name.to_str()
                    && remove(name)?
                {
                    break;
                }
            }
        }
        Ok(())
    }
    #[cfg(unix)]
    fn remove_created(&self) -> Result<()> {
        use rustix::fs::{AtFlags, Dir, fstat, statat, unlinkat};
        use std::os::unix::ffi::OsStrExt;
        // Erase even if the output was moved out of the held directory.
        self.file.set_len(0)?;
        let identity = fstat(&self.file).map_err(io::Error::from)?;
        let remove = |name: &std::ffi::OsStr| -> Result<bool> {
            match statat(&self.parent, name, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(s) if (s.st_dev, s.st_ino) == (identity.st_dev, identity.st_ino) => {
                    unlinkat(&self.parent, name, AtFlags::empty()).map_err(io::Error::from)?;
                    Ok(true)
                }
                Ok(_) | Err(rustix::io::Errno::NOENT) => Ok(false),
                Err(e) => Err(io::Error::from(e).into()),
            }
        };
        if !remove(&self.name)? {
            for e in Dir::read_from(&self.parent).map_err(io::Error::from)? {
                let e = e.map_err(io::Error::from)?;
                if remove(std::ffi::OsStr::from_bytes(e.file_name().to_bytes()))? {
                    break;
                }
            }
        }
        Ok(())
    }
    pub(super) fn finish(self, result: Result<()>) -> Result<()> {
        let result = result.and_then(|()| {
            self.file.sync_all()?;
            crate::blobdir::sync_dir(&self.parent)?;
            #[cfg(any(unix, windows))]
            self.check_name()?;
            Ok(())
        });
        if result.is_err() {
            #[cfg(any(unix, windows))]
            self.remove_created()?;
            crate::blobdir::sync_dir(&self.parent)?;
        }
        result
    }
}
