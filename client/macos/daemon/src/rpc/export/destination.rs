//! Pin directories by descriptor. Neither a name collision nor a replaced
//! directory entry may turn a create into a write through a symlink.
use super::TransferJob;
use crate::error::invalid;
use anyhow::Result;
use rustix::{
    fs::{AtFlags, Mode, OFlags, mkdirat, openat, statat, unlinkat},
    io::Errno,
};
use std::{
    fs::{self, File},
    io::{self, Write},
    os::unix::fs::MetadataExt,
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, UNIX_EPOCH},
};

fn directory(parent: &File, name: &std::ffi::OsStr) -> io::Result<File> {
    Ok(openat(
        parent,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        Mode::empty(),
    )?
    .into())
}

type Identity = (u64, u64);
fn identity(file: &File) -> io::Result<Identity> {
    let m = file.metadata()?;
    Ok((m.dev(), m.ino()))
}

#[derive(Clone)]
pub(super) struct Directory {
    fd: Arc<File>,
    forbidden: Identity,
}
impl Directory {
    pub fn root(path: &Path, state: &Path) -> Result<Self> {
        if !path.is_absolute() {
            return Err(invalid());
        }
        let path: std::path::PathBuf = path.components().collect();
        if !path.symlink_metadata().is_ok_and(|m| m.is_dir()) {
            return Err(invalid());
        }
        let path = path.canonicalize()?;
        if path.starts_with(state) {
            return Err(invalid());
        }
        let mut fd = File::open("/")?;
        for part in path.strip_prefix("/")?.iter() {
            fd = directory(&fd, part)?;
        }
        let m = fs::metadata(state)?;
        let root = Self {
            fd: Arc::new(fd),
            forbidden: (m.dev(), m.ino()),
        };
        root.check()?;
        Ok(root)
    }
    fn check(&self) -> Result<()> {
        // Also catches case-insensitive aliases, or a held directory moved
        // underneath vault storage since the first pass.
        let mut dir = self.fd.try_clone()?;
        loop {
            let id = identity(&dir)?;
            if id == self.forbidden {
                return Err(invalid());
            }
            let parent = directory(&dir, "..".as_ref())?;
            if identity(&parent)? == id {
                return Ok(());
            }
            dir = parent;
        }
    }
    pub fn subdir(&self, name: &str, job: &TransferJob) -> Result<Self> {
        self.check()?;
        let (name, ()) = unique(name, true, job, |s| mkdirat(&*self.fd, s, Mode::RWXU))?;
        let fd = directory(&self.fd, name.as_ref())?;
        Ok(Self {
            fd: Arc::new(fd),
            forbidden: self.forbidden,
        })
    }
    fn file(&self, name: &str, job: &TransferJob) -> Result<Output> {
        self.check()?;
        let (name, fd) = unique(name, false, job, |s| {
            openat(
                &*self.fd,
                s,
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::RUSR | Mode::WUSR,
            )
        })?;
        Ok(Output {
            parent: self.clone(),
            name,
            file: fd.into(),
            complete: false,
        })
    }
}

// EOF cleanup cannot wait for the FIFO worker (it may be blocked on the
// network or stdout). Share ownership of its single incomplete local file;
// never hold this mutex over a network read, progress event, or throttle sleep.
#[derive(Clone, Default)]
pub(in crate::rpc) struct PartialFile {
    slot: Arc<Mutex<Option<Output>>>,
}
impl PartialFile {
    pub fn discard(&self) {
        self.slot.lock().unwrap().take();
    }
    pub(super) fn create(
        &self,
        parent: &Directory,
        name: &str,
        job: &TransferJob,
    ) -> Result<Writing<'_>> {
        let mut slot = self.slot.lock().unwrap();
        *slot = Some(parent.file(name, job)?);
        Ok(Writing(self))
    }
}
pub(super) struct Writing<'a>(&'a PartialFile);
impl Writing<'_> {
    pub fn write(&self, bytes: &[u8]) -> Result<()> {
        let mut slot = self.0.slot.lock().unwrap();
        let out = slot.as_mut().ok_or(ssync_core::SsyncError::Cancelled)?;
        out.check()?;
        Ok(out.file.write_all(bytes)?)
    }
    pub fn finish(self, mtime_ms: i64) -> Result<()> {
        let mut slot = self.0.slot.lock().unwrap();
        slot.take()
            .ok_or(ssync_core::SsyncError::Cancelled)?
            .finish(mtime_ms)
    }
}
impl Drop for Writing<'_> {
    fn drop(&mut self) {
        self.0.discard();
    }
}

fn unique<T>(
    name: &str,
    dir: bool,
    job: &TransferJob,
    mut create: impl FnMut(&str) -> rustix::io::Result<T>,
) -> Result<(String, T)> {
    let extension = (!dir)
        .then(|| Path::new(name).extension())
        .flatten()
        .and_then(|s| s.to_str());
    let (stem, suffix) =
        extension.map_or((name, ""), |ext| name.split_at(name.len() - ext.len() - 1));
    for i in 1..=u32::MAX {
        job.check()?;
        let candidate = if i == 1 {
            name.to_owned()
        } else {
            let marker = format!(" ({i})");
            let budget = ssync_format::name::MAX_NAME_BYTES - marker.len();
            let suffix = &suffix[..suffix.floor_char_boundary(budget)];
            let stem = &stem[..stem.floor_char_boundary(budget - suffix.len())];
            format!("{stem}{marker}{suffix}")
        };
        match create(&candidate) {
            Ok(entry) => return Ok((candidate, entry)),
            Err(Errno::EXIST) => continue,
            Err(e) => return Err(io::Error::from(e).into()),
        }
    }
    Err(invalid())
}

struct Output {
    parent: Directory,
    name: String,
    file: File,
    complete: bool,
}
impl Output {
    fn same_entry(&self) -> io::Result<bool> {
        let st = statat(
            &*self.parent.fd,
            self.name.as_str(),
            AtFlags::SYMLINK_NOFOLLOW,
        )?;
        let opened = rustix::fs::fstat(&self.file)?;
        Ok((st.st_dev, st.st_ino) == (opened.st_dev, opened.st_ino))
    }
    fn check(&self) -> Result<()> {
        self.parent.check()?;
        if !self.same_entry()? || self.file.metadata()?.nlink() != 1 {
            return Err(invalid());
        }
        Ok(())
    }
    fn finish(mut self, mtime_ms: i64) -> Result<()> {
        if mtime_ms != 0 {
            let d = Duration::from_millis(mtime_ms.unsigned_abs());
            let time = if mtime_ms < 0 {
                UNIX_EPOCH.checked_sub(d)
            } else {
                UNIX_EPOCH.checked_add(d)
            };
            if let Some(time) = time {
                let _ = self.file.set_modified(time);
            }
        }
        self.file.sync_all()?;
        self.check()?;
        self.complete = true;
        Ok(())
    }
}
impl Drop for Output {
    fn drop(&mut self) {
        if !self.complete {
            // If renamed, erase via the held fd; never unlink a replacement.
            let _ = self.file.set_len(0);
            if self.same_entry().unwrap_or(false) {
                let _ = unlinkat(&*self.parent.fd, self.name.as_str(), AtFlags::empty());
            }
        }
    }
}
