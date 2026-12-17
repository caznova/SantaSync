//! A staged copy has no final name until all bytes are synced. Where the
//! filesystem supports unnamed inodes, an interrupted copy needs no cleanup.
use super::*;
use tempfile::NamedTempFile;

enum Stage {
    #[cfg(target_os = "linux")]
    Anonymous(File),
    Named(NamedTempFile),
}
impl Stage {
    fn create(root: &Path) -> io::Result<Self> {
        let tmp = directory::ensure_child(root, "tmp")?;
        #[cfg(target_os = "linux")]
        {
            use rustix::fs::{Mode, OFlags, open};
            use rustix::io::Errno;
            // Prefer scratch even for unnamed staging. On a separate scratch
            // mount only an *unnamed* journal-mount inode can be published
            // atomically. Never fall back to a named stage next to journal.
            let mount = if directory::mount_id(&tmp).map_err(io::Error::other)?
                == directory::mount_id(root).map_err(io::Error::other)?
            {
                &tmp
            } else {
                root
            };
            match open(
                mount,
                OFlags::RDWR | OFlags::CLOEXEC | OFlags::TMPFILE,
                Mode::RUSR | Mode::WUSR,
            ) {
                Ok(fd) => return Ok(Self::Anonymous(File::from(fd))),
                Err(Errno::OPNOTSUPP | Errno::ISDIR | Errno::INVAL) => (),
                Err(e) => return Err(e.into()),
            }
        }
        Ok(Self::Named(
            tempfile::Builder::new()
                .prefix(".ssync-evidence-")
                .tempfile_in(tmp)?,
        ))
    }

    fn file(&mut self) -> &mut File {
        match self {
            #[cfg(target_os = "linux")]
            Self::Anonymous(f) => f,
            Self::Named(f) => f.as_file_mut(),
        }
    }

    fn publish(&self, path: &Path) -> io::Result<()> {
        match self {
            #[cfg(target_os = "linux")]
            Self::Anonymous(f) => {
                use rustix::fs::{AtFlags, CWD, linkat};
                use std::os::fd::AsRawFd;
                // Via procfs so publication does not need CAP_DAC_READ_SEARCH.
                Ok(linkat(
                    CWD,
                    format!("/proc/self/fd/{}", f.as_raw_fd()),
                    CWD,
                    path,
                    AtFlags::SYMLINK_FOLLOW,
                )?)
            }
            Self::Named(f) => fs::hard_link(f.path(), path),
        }
    }
}

pub(super) fn copy(
    root: &Path,
    source: impl Read,
    length: u64,
    kind: &str,
    stamp: u64,
) -> Result<PathBuf> {
    let tmp = root.join("tmp");
    let missing = !tmp.try_exists()?;
    let result = copy_inner(root, source, length, kind, stamp);
    if result.is_err() && missing && tmp.try_exists()? {
        // The named fallback recreated this directory under our lock.
        // Only undo that creation, never remove an existing directory.
        fs::remove_dir(&tmp)?;
        sync_dir(root)?;
    }
    result
}

fn copy_inner(
    root: &Path,
    source: impl Read,
    length: u64,
    kind: &str,
    mut stamp: u64,
) -> Result<PathBuf> {
    let mut temp = Stage::create(root)?;
    let receipt = Receipt::copy(source.take(length), temp.file())?;
    ensure!(receipt.length == length, "short evidence copy");
    journal::sync(temp.file())?;
    temp.file().rewind()?;
    ensure!(
        receipt.matches(temp.file())?,
        "journal evidence read-back mismatch"
    );
    loop {
        let path = root.join(format!("journal.{kind}-{stamp}"));
        match temp.publish(&path) {
            Ok(()) => {
                drop(temp);
                sync_dir(root)?;
                return Ok(path);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                stamp = stamp
                    .checked_add(1)
                    .context("journal evidence timestamp overflow")?
            }
            Err(e) => return Err(e.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_copy_does_not_leave_a_recreated_tmp_directory() {
        let root = tempfile::tempdir().unwrap();
        assert!(copy(root.path(), io::empty(), 1, "damaged", 1).is_err());
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);
    }
}
