use anyhow::{Context, ensure};
use std::{
    fs::{self, File},
    io,
    os::unix::fs::{DirBuilderExt, FileExt, MetadataExt},
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
};
use tempfile::{NamedTempFile, TempPath};
use tokio::sync::watch;

pub(crate) struct Directory {
    pub root: PathBuf,
    pub initialize: bool,
    pub bodies: crate::space::Bodies,
    _root_guard: HeldLock,
    lock: OnceLock<HeldLock>,
    probes: std::sync::Mutex<ProbeState>,
    _lease: watch::Receiver<()>,
}

#[derive(Default)]
enum ProbeState {
    #[default]
    Ready,
    RetryAt(std::time::Instant),
    Testing,
}

#[derive(Debug)]
struct HeldLock(File);

impl HeldLock {
    fn acquire(file: File) -> anyhow::Result<Self> {
        file.try_lock()
            .context("cannot acquire data directory LOCK")?;
        Ok(Self(file))
    }
}

impl std::ops::Deref for HeldLock {
    type Target = File;
    fn deref(&self) -> &File {
        &self.0
    }
}

impl Drop for HeldLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

pub(crate) fn sync_dir(path: &Path) -> io::Result<()> {
    File::open(path)?.sync_all()
}

/// Collect every entry from a directory listing stream, propagating any
/// `readdir` I/O error instead of silently dropping entries.
pub(crate) fn collect_dir_entries<T>(
    entries: impl IntoIterator<Item = io::Result<T>>,
) -> io::Result<Vec<T>> {
    entries.into_iter().collect()
}

pub(crate) fn identity(path: &Path) -> io::Result<(u64, u64)> {
    let m = fs::metadata(path)?;
    Ok((m.dev(), m.ino()))
}

// Always sync the parent, including on a retry after an earlier fsync failure.
pub(crate) fn ensure_child(parent: &Path, name: &str) -> io::Result<PathBuf> {
    let path = create_child(parent, name)?;
    sync_dir(parent)?;
    Ok(path)
}

/// The caller must fence `parent` before relying on this entry's durability.
pub(crate) fn create_child(parent: &Path, name: &str) -> io::Result<PathBuf> {
    create_child_status(parent, name).map(|(path, _)| path)
}

pub(crate) fn create_child_status(parent: &Path, name: &str) -> io::Result<(PathBuf, bool)> {
    let path = parent.join(name);
    match fs::create_dir(&path) {
        Ok(()) => Ok((path, true)),
        Err(e)
            if e.kind() == io::ErrorKind::AlreadyExists
                && fs::symlink_metadata(&path)?.is_dir() =>
        {
            Ok((path, false))
        }
        Err(e) => Err(e),
    }
}

fn create_root(path: &Path) -> io::Result<()> {
    if !path.try_exists()? {
        let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        create_root(parent)?;
        match fs::DirBuilder::new().mode(0o700).create(path) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
            other => other?,
        }
        sync_dir(parent)?;
    }
    Ok(())
}

pub(crate) fn check_shape(root: &Path) -> anyhow::Result<()> {
    // The root entry `format` is reserved for the managed store format
    // (managed.rs): a version 1 server must never open, initialize or serve
    // a directory carrying it, whatever else it holds.
    match fs::symlink_metadata(root.join(crate::managed::FORMAT_FILE)) {
        Ok(_) => anyhow::bail!(
            "reserved entry {:?} in {}: managed format directories are not \
             version 1 data directories; this build never serves them",
            crate::managed::FORMAT_FILE,
            root.display()
        ),
        Err(e) if e.kind() == io::ErrorKind::NotFound => (),
        Err(e) => return Err(e.into()),
    }
    match fs::symlink_metadata(root.join("meta.sqlite")) {
        Ok(_) => anyhow::bail!("unsupported old meta.sqlite layout"),
        Err(e) if e.kind() == io::ErrorKind::NotFound => (),
        Err(e) => return Err(e.into()),
    }
    for (name, directory) in [
        ("journal", false),
        ("LOCK", false),
        ("tmp", true),
        ("blobs", true),
        ("packs", true),
    ] {
        match fs::symlink_metadata(root.join(name)) {
            Ok(m) => {
                ensure!(
                    if directory { m.is_dir() } else { m.is_file() },
                    "invalid data directory entry: {name}"
                );
                if name == "journal" || name == "packs" {
                    let same_device = m.dev() == fs::metadata(root)?.dev();
                    #[cfg(target_os = "linux")]
                    let same_mount = same_device && mount_id(&root.join(name))? == mount_id(root)?;
                    #[cfg(not(target_os = "linux"))]
                    let same_mount = same_device;
                    ensure!(
                        same_mount,
                        "{name} is a separate mount; mount the directory instead"
                    );
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
    }
    let tmp = root.join("tmp");
    let exists = tmp.try_exists()?;
    // A missing tmp would be created directly on the root mount. Verify
    // this without having to create it (also on a read-only restore).
    let mount = if exists { tmp.as_path() } else { root };
    let scratch = identity(mount)?;
    ensure!(
        !exists || scratch != identity(root)?,
        "tmp is the data directory"
    );
    let blobs = root.join("blobs");
    if blobs.try_exists()? {
        let store = identity(&blobs)?;
        ensure!(!exists || scratch != store, "tmp is the blobs directory");
        ensure!(
            scratch.0 == store.0,
            "tmp and blobs are on different filesystems; atomic rename unavailable"
        );
        #[cfg(target_os = "linux")]
        ensure!(
            mount_id(mount)? == mount_id(&blobs)?,
            "tmp and blobs are on different mounts; atomic rename unavailable"
        );
    }
    Ok(())
}

// Linux rejects rename across *mounts* even on the same device. Inspect the
// directory descriptors, not path prefixes (which miss bind mounts).
#[cfg(target_os = "linux")]
pub(crate) fn mount_id(path: &Path) -> anyhow::Result<u64> {
    mount_id_fd(&File::open(path)?)
}

#[cfg(target_os = "linux")]
pub(crate) fn mount_id_fd(file: &File) -> anyhow::Result<u64> {
    use std::os::fd::AsRawFd;
    let info = fs::read_to_string(format!("/proc/self/fdinfo/{}", file.as_raw_fd()))?;
    Ok(info
        .lines()
        .find_map(|l| l.strip_prefix("mnt_id:"))
        .context("missing mount ID for atomic rename check")?
        .trim()
        .parse()?)
}

const PREFIX: &str = ".ssync-";
fn owned(entry: &fs::DirEntry) -> io::Result<bool> {
    Ok(entry
        .file_name()
        .as_encoded_bytes()
        .starts_with(PREFIX.as_bytes())
        && entry.file_type()?.is_file())
}

fn interrupted_init(root: &Path) -> io::Result<bool> {
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        match entry.file_name().to_str() {
            Some("LOCK") => (),
            Some("blobs") if fs::read_dir(entry.path())?.next().transpose()?.is_none() => (),
            Some("packs") => {
                for item in fs::read_dir(entry.path())? {
                    let item = item?;
                    if item.file_name() != "index" {
                        return Ok(false);
                    }
                    if !item.file_type()?.is_file() {
                        return Ok(false);
                    }
                }
            }
            Some("tmp") => {
                for item in fs::read_dir(entry.path())? {
                    if !owned(&item?)? {
                        return Ok(false);
                    }
                }
            }
            _ => return Ok(false),
        }
    }
    Ok(true)
}

// Coordinate creation of LOCK with offline checks of lockless clean copies.
// Both operations re-check the directory after taking this inode lock.
fn lock_root(root: &Path) -> anyhow::Result<HeldLock> {
    HeldLock::acquire(File::open(root)?)
}

pub(crate) struct OfflineLock {
    _root: HeldLock,
    _file: Option<HeldLock>,
}

impl OfflineLock {
    pub(crate) fn clone_locked_root(&self) -> io::Result<File> {
        self._root.try_clone()
    }
}

// A stopped copy need not contain LOCK. In that case retain the root lock,
// excluding a start creating LOCK, without creating anything in the copy.
pub(crate) enum OfflineMode {
    Verify { source_stopped: bool },
    Recover,
}
pub(crate) fn offline_lock(root: &Path, mode: OfflineMode) -> anyhow::Result<OfflineLock> {
    let guard = lock_root(root)?;
    let path = root.join("LOCK");
    match fs::symlink_metadata(&path) {
        Ok(m) => {
            ensure!(m.is_file(), "invalid LOCK");
            let file = HeldLock::acquire(File::open(path)?)?;
            marker_complete(&file)?;
            Ok(OfflineLock {
                _root: guard,
                _file: Some(file),
            })
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if root.join("journal").try_exists()? {
                match mode {
                    OfflineMode::Verify {
                        source_stopped: true,
                    } => (),
                    OfflineMode::Verify {
                        source_stopped: false,
                    } => anyhow::bail!(
                        "journal without LOCK: first ensure no server uses this directory, then pass --source-stopped"
                    ),
                    OfflineMode::Recover => anyhow::bail!("{MISSING_LOCK}"),
                }
            }
            Ok(OfflineLock {
                _root: guard,
                _file: None,
            })
        }
        Err(e) => Err(e.into()),
    }
}

const MARK: &[u8] = b"ssync-data 1\n";

pub(crate) fn marker_complete(file: &File) -> anyhow::Result<bool> {
    let n = usize::try_from(file.metadata()?.len())?;
    ensure!(n <= MARK.len(), "unknown LOCK marker");
    let mut marker = [0; MARK.len()];
    file.read_exact_at(&mut marker[..n], 0)?;
    ensure!(MARK.starts_with(&marker[..n]), "unknown LOCK marker");
    Ok(n == MARK.len())
}

fn probe_full(e: &anyhow::Error) -> bool {
    e.chain().any(|cause| {
        let kind = cause
            .downcast_ref::<io::Error>()
            .map(io::Error::kind)
            .or_else(|| {
                cause
                    .downcast_ref::<rustix::io::Errno>()
                    .map(|n| io::Error::from(*n).kind())
            });
        matches!(
            kind,
            Some(io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded)
        )
    })
}

const MISSING_LOCK: &str =
    "journal without LOCK: first ensure no server uses this directory, then create an empty LOCK";

impl Directory {
    pub fn check_lock_name(&self) -> io::Result<()> {
        let file = self.lock.get().ok_or(io::ErrorKind::InvalidData)?;
        crate::journal::check_named_file(file, &self.root.join("LOCK"))
    }

    pub fn mark_initialized(&self) -> anyhow::Result<()> {
        // Positional I/O on the locked inode, never a rename or truncate. A
        // partial marker can be completed after validating the published DB.
        let lock = self.lock.get().context("missing accepted directory LOCK")?;
        if !marker_complete(lock)? {
            lock.write_all_at(MARK, 0)?;
        }
        lock.sync_all()?;
        ensure!(
            lock.metadata()?.len() == MARK.len() as u64
                && crate::readback::matches_bytes_at(lock, 0, MARK)?,
            "LOCK marker read-back mismatch"
        );
        Ok(())
    }

    pub fn temp_file(&self) -> io::Result<NamedTempFile> {
        tempfile::Builder::new()
            .prefix(PREFIX)
            .tempfile_in(self.root.join("tmp"))
    }

    pub fn prepare_storage(&self) -> anyhow::Result<()> {
        let started =
            !self.initialize && self.lock.get().is_some() && self.root.join("tmp").try_exists()?;
        // During initialization create the named lock under the root lock.
        // Keep both: losing a name must not permit another writer.
        if self.lock.get().is_none() {
            let lock = HeldLock::acquire(File::create_new(self.root.join("LOCK"))?)?;
            self.lock
                .set(lock)
                .map_err(|_| anyhow::anyhow!("LOCK already acquired"))?;
        }
        init_step("lock");
        if let Some(parent) = self.root.parent() {
            sync_dir(parent)?;
        }
        if self.initialize {
            ensure_child(&self.root, "blobs")?;
            init_step("blobs");
        }
        ensure_child(&self.root, "tmp")?;
        init_step("tmp");
        check_shape(&self.root)?;
        let meta = self.root.join("journal");
        if crate::space::available(
            if self.initialize { &self.root } else { &meta },
            &self.root.join("blobs"),
        )? == 0
        {
            diagnostic!(
                "warning: filesystem at {} reports zero available blocks; writes will return 507",
                self.root.display()
            );
        }
        match self.probe_storage() {
            Err(e) if started && probe_full(&e) => {
                self.probe_failure(&e);
                Ok(())
            }
            result => result,
        }
    }

    pub(crate) fn probe_storage(&self) -> anyhow::Result<()> {
        // Exercise link and atomic replacement on the shared mount. Keep ALL
        // probe names in tmp: even a kill here can't contaminate a blob shard.
        rustix::fs::accessat(
            rustix::fs::CWD,
            self.root.join("blobs"),
            rustix::fs::Access::WRITE_OK | rustix::fs::Access::EXEC_OK,
            rustix::fs::AtFlags::EACCESS,
        )
        .context("cannot create entries in blobs/")?;
        let source = self.temp_file()?;
        let link = source.path().with_extension("link");
        fs::hard_link(source.path(), &link)
            .context("tmp/blobs filesystem lacks usable hard links")?;
        let link = TempPath::try_from_path(link)?;
        let target = self.temp_file()?.into_temp_path();
        fs::rename(&link, &target).context("tmp/blobs filesystem lacks atomic rename")?;
        target.close()?;
        source.close()?;
        sync_dir(&self.root.join("tmp"))?;
        Ok(())
    }

    fn probe_failure(&self, e: &anyhow::Error) {
        diagnostic!("storage capability tests failed: {e:#}; writes disabled until tests pass");
        *self.probes.lock().unwrap() =
            ProbeState::RetryAt(std::time::Instant::now() + std::time::Duration::from_secs(60));
    }

    pub async fn reserve_write(
        self: &Arc<Self>,
        length: u64,
    ) -> crate::error::Result<crate::space::Reservation> {
        self.ensure_write_ready().await?;
        Ok(self.bodies.reserve(length, Some(&self.root))?)
    }

    pub(crate) async fn ensure_write_ready(self: &Arc<Self>) -> crate::error::Result<()> {
        let retry = {
            let mut state = self.probes.lock().unwrap();
            match *state {
                ProbeState::Ready => false,
                ProbeState::RetryAt(t) if std::time::Instant::now() >= t => {
                    *state = ProbeState::Testing;
                    true
                }
                _ => return Err(io::Error::from(io::ErrorKind::StorageFull).into()),
            }
        };
        if retry {
            // Publish the result even if the initiating HTTP request goes away.
            let dir = self.clone();
            tokio::task::spawn_blocking(move || match dir.probe_storage() {
                Ok(()) => {
                    *dir.probes.lock().unwrap() = ProbeState::Ready;
                    Ok(())
                }
                Err(e) => {
                    dir.probe_failure(&e);
                    Err(io::Error::from(io::ErrorKind::StorageFull))
                }
            })
            .await
            .map_err(|_| crate::error::Error::Internal)??;
        }
        Ok(())
    }

    pub fn clean_tmp(root: &Path) -> io::Result<()> {
        let entries = match fs::read_dir(root.join("tmp")) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            other => other?,
        };
        for entry in entries {
            let entry = entry?;
            if owned(&entry)? {
                fs::remove_file(entry.path())?;
            } else {
                diagnostic!("leaving unexpected tmp entry {:?}", entry.file_name());
            }
        }
        Ok(())
    }

    pub(crate) fn clone_locked_root(&self) -> io::Result<File> {
        self._root_guard.try_clone()
    }

    pub fn open(root: &Path) -> anyhow::Result<(Arc<Self>, watch::Sender<()>)> {
        let root = std::path::absolute(root)?;
        create_root(&root).context("cannot create data directory")?;
        let root = root.canonicalize()?;
        init_step("root");
        let path = root.join("LOCK");
        // Serialize lock-file creation with checks of lockless copies.
        let root_guard = lock_root(&root)?;
        let lock = OnceLock::new();
        match fs::symlink_metadata(&path) {
            Ok(m) => {
                ensure!(m.is_file(), "invalid LOCK");
                let file = File::options().read(true).write(true).open(&path)?;
                lock.set(HeldLock::acquire(file)?).expect("new lock cell");
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
        check_shape(&root)?;
        let initialize = !root.join("journal").try_exists()?;
        if initialize {
            if let Some(file) = lock.get() {
                ensure!(
                    file.metadata()?.len() == 0 && interrupted_init(&root)?,
                    "missing journal in nonempty data directory"
                );
            } else {
                ensure!(
                    fs::read_dir(&root)?.next().transpose()?.is_none(),
                    "missing journal in nonempty directory without LOCK"
                );
            }
        } else {
            marker_complete(lock.get().context(MISSING_LOCK)?)?;
            ensure!(
                root.join("blobs").try_exists()?,
                "missing blobs/ next to journal"
            );
        }
        let (released, lease) = watch::channel(());
        Ok((
            Arc::new(Self {
                root,
                initialize,
                _root_guard: root_guard,
                lock,
                probes: Default::default(),
                _lease: lease,
                bodies: Default::default(),
            }),
            released,
        ))
    }
}

#[test]
fn lifetime_lock_releases_even_with_a_transient_duplicate_fd() {
    // A concurrent fork can inherit an fd briefly, even with CLOEXEC. It
    // must not extend our lock beyond the lifetime of the logical guard.
    let root = tempfile::tempdir().unwrap();
    let guard = lock_root(root.path()).unwrap();
    let duplicate = guard.try_clone().unwrap();
    assert!(lock_root(root.path()).is_err());
    drop(guard);
    let next = lock_root(root.path()).unwrap();
    drop((duplicate, next));
}

// Test-only rendezvous with the child-process crash harness.
pub(super) fn init_step(_name: &str) {
    #[cfg(test)]
    if std::env::var("SSYNC_TEST_INIT_STOP").as_deref() == Ok(_name) {
        println!("at-init-step:{_name}");
        loop {
            std::thread::park();
        }
    }
}
