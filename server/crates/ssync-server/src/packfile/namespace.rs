use super::*;
use std::{ffi::CStr, os::unix::fs::MetadataExt};

use rustix::fs::{self as at, AtFlags, Dir, FileType, Mode, OFlags};

pub(super) fn open_directory(path: &Path) -> io::Result<File> {
    Ok(at::open(
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?
    .into())
}

fn open_packs(data: &File) -> io::Result<File> {
    Ok(at::openat(
        data,
        "packs",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?
    .into())
}

fn require_same_mount(a: &File, b: &File) -> io::Result<()> {
    let same = a.metadata()?.dev() == b.metadata()?.dev();
    #[cfg(target_os = "linux")]
    let same = same
        && crate::directory::mount_id_fd(a).map_err(io::Error::other)?
            == crate::directory::mount_id_fd(b).map_err(io::Error::other)?;
    if !same {
        return Err(invalid("pack entry crosses a mount boundary"));
    }
    Ok(())
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

fn identity(file: &File) -> io::Result<(u64, u64)> {
    let m = file.metadata()?;
    Ok((m.dev(), m.ino()))
}

fn require_same_file(a: &File, b: &File) -> io::Result<()> {
    if identity(a)? != identity(b)? {
        return Err(invalid("pack namespace generation changed"));
    }
    require_same_mount(a, b)
}

pub(super) struct Namespace {
    data_path: PathBuf,
    data: File,
    packs: File,
}

impl Namespace {
    pub fn try_clone(&self) -> io::Result<Self> {
        self.validate()?;
        Ok(Self {
            data_path: self.data_path.clone(),
            data: self.data.try_clone()?,
            packs: self.packs.try_clone()?,
        })
    }

    pub fn open(data_path: &Path, data: File, create: bool) -> io::Result<Option<Self>> {
        require_same_file(&data, &open_directory(data_path)?)?;
        if create {
            crate::ownership::ensure_exclusive_fd(&data).map_err(io::Error::other)?;
        }
        let packs = match open_packs(&data) {
            Ok(packs) => packs,
            Err(e) if e.kind() == io::ErrorKind::NotFound && create => {
                match at::mkdirat(&data, "packs", Mode::from_raw_mode(0o755)) {
                    Ok(()) | Err(rustix::io::Errno::EXIST) => (),
                    Err(e) => return Err(e.into()),
                }
                open_packs(&data)?
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let ns = Self {
            data_path: data_path.to_path_buf(),
            data,
            packs,
        };
        ns.validate()?;
        if create {
            // Also fence a retry after an earlier directory sync failure.
            ns.data.sync_all()?;
        }
        Ok(Some(ns))
    }

    pub fn validate(&self) -> io::Result<()> {
        require_same_file(&self.data, &open_directory(&self.data_path)?)?;
        require_same_file(&self.packs, &open_packs(&self.data)?)?;
        require_same_mount(&self.data, &self.packs)?;
        crate::ownership::ensure_exclusive_fd(&self.data).map_err(io::Error::other)?;
        crate::ownership::ensure_exclusive_fd(&self.packs).map_err(io::Error::other)
    }

    pub fn sync_directory(&self) -> io::Result<()> {
        self.validate()?;
        self.packs.sync_all()
    }

    pub fn entries(&self) -> io::Result<Dir> {
        Ok(Dir::read_from(&self.packs)?)
    }

    pub fn open_leaf(&self, name: &CStr, write: bool) -> io::Result<File> {
        let stat = at::statat(&self.packs, name, AtFlags::SYMLINK_NOFOLLOW)?;
        if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
            return Err(invalid("pack entry is not a regular file"));
        }
        let access = if write { OFlags::RDWR } else { OFlags::RDONLY };
        let file = at::openat(
            &self.packs,
            name,
            access | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )?
        .into();
        self.check_leaf(&file)?;
        let current = at::statat(&self.packs, name, AtFlags::SYMLINK_NOFOLLOW)?;
        let opened = at::fstat(&file)?;
        if FileType::from_raw_mode(current.st_mode) != FileType::RegularFile
            || (stat.st_dev, stat.st_ino) != (opened.st_dev, opened.st_ino)
            || (current.st_dev, current.st_ino) != (opened.st_dev, opened.st_ino)
        {
            return Err(invalid("pack entry changed during open"));
        }
        Ok(file)
    }

    fn check_leaf(&self, file: &File) -> io::Result<()> {
        let meta = file.metadata()?;
        if !meta.is_file()
            || meta.nlink() != 1
            || meta.uid() != crate::ownership::trusted_uid()
            || meta.mode() & 0o022 != 0
        {
            return Err(invalid(
                "unsafe pack file type, ownership, mode or link count",
            ));
        }
        require_same_mount(&self.packs, file)?;
        ssync_ownership::verify_descriptor(file).map_err(io::Error::other)
    }

    pub fn check_named(&self, name: &CStr, expected: Option<&File>) -> io::Result<()> {
        match (self.open_leaf(name, false), expected) {
            (Ok(found), Some(file)) => require_same_file(&found, file),
            (Err(e), None) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            (Err(e), _) => Err(e),
            (Ok(_), None) => Err(invalid("unexpected pack entry")),
        }
    }

    /// `found` must be the pinned `expected` generation: same inode and
    /// mount. The check a writer performs on the descriptor it is about to
    /// write through, so a name swapped between its validation and its open
    /// is refused before the first byte.
    pub fn check_pinned(&self, found: &File, expected: Option<&File>) -> io::Result<()> {
        match expected {
            Some(pinned) => require_same_file(found, pinned),
            None => Ok(()),
        }
    }

    fn create(&self, name: &CStr, mode: Mode) -> io::Result<File> {
        let file = at::openat(
            &self.packs,
            name,
            OFlags::CREATE | OFlags::EXCL | OFlags::RDWR | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            mode,
        )?
        .into();
        self.check_leaf(&file)?;
        self.check_named(name, Some(&file))?;
        Ok(file)
    }

    pub fn create_segment(&self, name: &CStr) -> io::Result<File> {
        self.validate()?;
        let file = self.create(name, Mode::from_raw_mode(0o644))?;
        self.packs.sync_all()?;
        self.data.sync_all()?;
        self.validate()?;
        self.check_named(name, Some(&file))?;
        Ok(file)
    }

    /// Remove a segment file by name after confirming the name still holds
    /// the pinned descriptor (same inode and mount, not a replacement).
    /// Open readers keep their descriptor of the unlinked inode. The caller
    /// guarantees the committed boundary no longer counts the file: only a
    /// retired segment or an uncommitted segment this process created.
    pub fn remove_segment(&self, name: &CStr, expected: &File) -> io::Result<()> {
        self.validate()?;
        self.check_leaf(expected)?;
        self.check_named(name, Some(expected))?;
        at::unlinkat(&self.packs, name, AtFlags::empty())?;
        self.packs.sync_all()
    }

    pub fn publish(
        &self,
        name: &CStr,
        expected: &mut Option<File>,
        bytes: &[u8],
    ) -> io::Result<()> {
        self.publish_stream(
            name,
            expected,
            |file| file.write_all(bytes),
            |file| read_back(file, bytes),
        )
    }

    pub fn publish_stream<T>(
        &self,
        name: &CStr,
        expected: &mut Option<File>,
        write: impl FnOnce(&mut File) -> io::Result<T>,
        mut verify: impl FnMut(&mut File) -> io::Result<()>,
    ) -> io::Result<T> {
        self.validate()?;
        self.check_named(name, expected.as_ref())?;
        let mut random = [0u8; 16];
        let (scratch, mut file) = loop {
            getrandom::fill(&mut random).map_err(io::Error::other)?;
            let scratch =
                std::ffi::CString::new(format!(".ssync-pack-{}", hex::encode(random))).unwrap();
            match self.create(&scratch, Mode::from_raw_mode(0o600)) {
                Ok(file) => break (scratch, file),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        };
        let result = (|| {
            let value = write(&mut file)?;
            #[cfg(test)]
            if name == c"committed" {
                super::lifecycle::reclaim_point("committed-written")?;
            }
            file.sync_all()?;
            #[cfg(test)]
            if name == c"committed" {
                super::lifecycle::reclaim_point("committed-synced")?;
            }
            verify(&mut file)?;
            self.validate()?;
            self.check_named(name, expected.as_ref())?;
            self.check_named(&scratch, Some(&file))?;
            at::renameat(&self.packs, scratch.as_c_str(), &self.packs, name)?;
            Ok(value)
        })();
        if result.is_err() {
            // Never infer ownership from the spelling of a directory entry.
            if self.validate().is_ok() && self.check_named(&scratch, Some(&file)).is_ok() {
                let _ = at::unlinkat(&self.packs, scratch.as_c_str(), AtFlags::empty());
            }
            return result;
        }
        #[cfg(test)]
        if name == c"committed" {
            super::lifecycle::reclaim_point("committed-renamed")?;
        }
        self.packs.sync_all()?;
        #[cfg(test)]
        if name == c"committed" {
            super::lifecycle::reclaim_point("committed-directory-synced")?;
        }
        let mut published = self.open_leaf(name, false)?;
        require_same_file(&file, &published)?;
        verify(&mut published)?;
        self.validate()?;
        *expected = Some(published);
        result
    }
}

fn read_back(file: &mut File, expected: &[u8]) -> io::Result<()> {
    file.seek(SeekFrom::Start(0))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    if bytes != expected {
        return Err(invalid("pack metadata read-back mismatch"));
    }
    Ok(())
}

pub(super) fn segment_name(number: u32) -> std::ffi::CString {
    std::ffi::CString::new(format!("{number:08}.pack")).unwrap()
}

pub(super) fn parse_segment_name(name: &str) -> anyhow::Result<u32> {
    let digits = name
        .strip_suffix(".pack")
        .context("unexpected pack entry")?;
    anyhow::ensure!(
        digits.len() == 8 && digits.bytes().all(|b| b.is_ascii_digit()),
        "invalid segment name"
    );
    Ok(digits.parse()?)
}
