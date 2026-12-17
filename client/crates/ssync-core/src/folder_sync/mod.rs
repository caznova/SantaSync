//! Selective local-to-vault synchronization. Only tracked files can be
//! removed; all mutations use their observed remote base and a log-head CAS.
mod select;
pub use select::Selection;

use crate::{
    ByteSource, CancelToken, ConflictPolicy, NodeKind, Request, Result, SsyncError,
    TransferProgress, UploadRequest, Vault, browse, preflight, upload::UploadBase,
};
use rusqlite::{OptionalExtension, params};
use rustix::{
    fs::{self, Dir, FlockOperation, Mode, OFlags},
    io::Errno,
};
use ssync_format::{Hash, Id};
use std::{
    ffi::OsStr,
    fs::{File, Metadata},
    io::Read,
    os::unix::{
        ffi::OsStrExt,
        fs::{FileExt, MetadataExt},
    },
    path::Path,
};
use zeroize::Zeroizing;

fn io(e: Errno) -> SsyncError {
    std::io::Error::from(e).into()
}
const DIR: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
const FILE: OFlags = OFlags::RDONLY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC)
    .union(OFlags::NONBLOCK);
const CACHE: &str = "CREATE TABLE IF NOT EXISTS folder_sync_files(
    scope BLOB NOT NULL, path TEXT NOT NULL, stamp BLOB NOT NULL, hash BLOB NOT NULL,
    node BLOB NOT NULL, seq INTEGER NOT NULL, scan BLOB NOT NULL,
    PRIMARY KEY(scope,path), UNIQUE(scope,node)) WITHOUT ROWID;
    CREATE INDEX IF NOT EXISTS folder_sync_inode ON folder_sync_files(scope,substr(stamp,1,16));
    CREATE TABLE IF NOT EXISTS folder_sync_pending(
        scope BLOB NOT NULL, path TEXT NOT NULL, node BLOB NOT NULL,
        PRIMARY KEY(scope,path)) WITHOUT ROWID;
    CREATE TABLE IF NOT EXISTS folder_sync_dirs(
        scope BLOB NOT NULL, path TEXT NOT NULL, node BLOB NOT NULL, seq INTEGER NOT NULL,
        PRIMARY KEY(scope,path), UNIQUE(scope,node)) WITHOUT ROWID;";

#[derive(Default, Debug)]
pub struct FolderSyncResult {
    pub added: u64,
    pub edited: u64,
    pub renamed: u64,
    pub deleted: u64,
    pub unchanged: u64,
    pub directories_created: u64,
    pub directories_removed: u64,
}

/// Device and inode of a folder source root, as the caller enrolled it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RootIdentity {
    pub dev: u64,
    pub ino: u64,
}

pub struct FolderSyncEngine<'a> {
    vault: &'a Vault,
    request: Request,
    root: File,
    root_path: std::path::PathBuf,
    remote: Id,
    scope: Hash,
    selection: Selection,
    private: (u64, u64),
    // The enrolled root, when the caller supplied one. Every check proves the
    // held descriptor is still that directory.
    expected_root: Option<RootIdentity>,
    closed: CancelToken,
    running: std::sync::RwLock<()>,
}

// The walk and every later path proof use the same no-crossing open. Linux
// needs NO_XDEV as bind mounts can have the same st_dev as their parent.
fn open_child(parent: &File, name: &str, flags: OFlags) -> std::result::Result<File, Errno> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let fd = fs::openat2(
        parent,
        name,
        flags,
        Mode::empty(),
        fs::ResolveFlags::NO_XDEV,
    )?;
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    let fd = fs::openat(parent, name, flags, Mode::empty())?;
    if fs::fstat(&fd)?.st_dev != fs::fstat(parent)?.st_dev {
        return Err(Errno::XDEV);
    }
    Ok(fd.into())
}
const SCAN_BATCH: usize = 512;

struct Run<'e, 'v> {
    engine: &'e FolderSyncEngine<'v>,
    request: Request,
    // None means a name was seen but not inspected. Never infer absence there,
    // even if the mount disappears before reconciliation.
    dirs: std::sync::Mutex<std::collections::HashMap<String, Option<(u64, u64)>>>,
    // Bounded batch of unchanged paths awaiting a single scan-token UPDATE.
    seen: std::sync::Mutex<Vec<String>>,
}
impl<'v> std::ops::Deref for Run<'_, 'v> {
    type Target = FolderSyncEngine<'v>;
    fn deref(&self) -> &Self::Target {
        self.engine
    }
}
fn identity(m: &Metadata) -> (u64, u64) {
    (m.dev(), m.ino())
}

fn contains(mut dir: File, target: (u64, u64)) -> Result<bool> {
    loop {
        let current = identity(&dir.metadata()?);
        if current == target {
            return Ok(true);
        }
        let parent = File::from(fs::openat(&dir, "..", DIR, Mode::empty()).map_err(io)?);
        if identity(&parent.metadata()?) == current {
            return Ok(false);
        }
        dir = parent;
    }
}

fn stamp(m: &Metadata) -> Vec<u8> {
    [
        m.dev(),
        m.ino(),
        m.len(),
        m.mtime() as u64,
        m.mtime_nsec() as u64,
        m.ctime() as u64,
        m.ctime_nsec() as u64,
    ]
    .into_iter()
    .flat_map(u64::to_be_bytes)
    .collect()
}

struct Source(File);
impl ByteSource for Source {
    fn len(&self) -> Result<u64> {
        Ok(self.0.metadata()?.len())
    }
    fn read(&self, offset: u64, len: u32) -> Result<Vec<u8>> {
        let mut out = vec![0; len as usize];
        self.0.read_exact_at(&mut out, offset)?;
        Ok(out)
    }
}
impl TransferProgress for Source {
    fn on_progress(&self, _: u64, _: u64) {}
}

struct Tracked {
    path: String,
    stamp: Vec<u8>,
    hash: Hash,
    id: Id,
    seq: u64,
}
fn tracked(r: &rusqlite::Row<'_>) -> rusqlite::Result<Tracked> {
    Ok(Tracked {
        path: r.get(0)?,
        stamp: r.get(1)?,
        hash: r.get(2)?,
        id: r.get(3)?,
        seq: r.get(4)?,
    })
}
fn conflict(message: &str) -> SsyncError {
    SsyncError::Conflict(message.into())
}

impl<'a> FolderSyncEngine<'a> {
    pub fn open(
        vault: &'a Vault,
        root: &Path,
        remote_id: &str,
        selection: Selection,
    ) -> Result<Self> {
        let request = vault.unlocked()?.request()?;
        let remote = browse::parse(remote_id)?;
        let root_path = std::path::absolute(root)?;
        let root = File::from(fs::open(&root_path, DIR, Mode::empty()).map_err(io)?);
        let root_id = identity(&root.metadata()?);
        let data = vault.resume(&request)?.0.data.clone();
        let private_dir = File::from(fs::open(&data, DIR, Mode::empty()).map_err(io)?);
        let private = identity(&private_dir.metadata()?);
        if contains(root.try_clone()?, private)? || contains(private_dir, root_id)? {
            return Err(SsyncError::InvalidArgument(
                "folder source and vault state must be disjoint".into(),
            ));
        }
        let mut hasher = blake3::Hasher::new();
        hasher.update(&remote);
        hasher.update(&root_id.0.to_be_bytes());
        hasher.update(&root_id.1.to_be_bytes());
        hasher.update(root_path.as_os_str().as_bytes());
        Ok(Self {
            vault,
            request,
            root,
            root_path,
            remote,
            scope: *hasher.finalize().as_bytes(),
            selection,
            private,
            expected_root: None,
            closed: Default::default(),
            running: Default::default(),
        })
    }

    /// [`Self::open`] bound to the root identity the caller enrolled. The
    /// descriptor this engine owns must already be that directory, or nothing
    /// is returned; every later sync and remote mutation proves it again. The
    /// comparison is `fstat` on that descriptor, never a lookup of the pathname.
    pub fn open_with_root_identity(
        vault: &'a Vault,
        root: &Path,
        remote_id: &str,
        selection: Selection,
        expected: RootIdentity,
    ) -> Result<Self> {
        let engine = Self::open(vault, root, remote_id, selection)?;
        engine.check_root_identity(expected)?;
        Ok(Self {
            expected_root: Some(expected),
            ..engine
        })
    }

    /// Proves the descriptor this engine owns (`fstat`) is the enrolled root.
    /// A pathname cannot stand in for it: once the name is replaced, the two
    /// disagree. This binds the held directory only. It is not a
    /// publication-time mount-safety check, and [`Self::sync_once`] separately
    /// requires the path to still name that directory.
    pub fn check_root_identity(&self, expected: RootIdentity) -> Result<()> {
        if identity(&self.root.metadata()?) == (expected.dev, expected.ino) {
            return Ok(());
        }
        Err(conflict("folder source is not the enrolled root"))
    }

    /// Permanently stop this engine and drain its folder work before returning.
    pub fn close(&self) {
        self.closed.cancel();
        drop(self.running.write().unwrap());
    }

    pub fn sync_once(&self, cancel: &CancelToken) -> Result<FolderSyncResult> {
        let _run = self.running.read().unwrap();
        let stop = std::sync::Arc::new(ssync_net::TransportInterrupt::new());
        let mut request = self.request.clone();
        self.closed.register(&stop)?;
        cancel.register(&stop)?;
        self.vault.resume(&request)?.transfers.0.register(&stop)?;
        if let Some(remote) = request.remote.disposable(stop) {
            request.remote = remote;
        }
        Run {
            engine: self,
            request,
            dirs: Default::default(),
            seen: Default::default(),
        }
        .sync(cancel)
    }
}
impl Run<'_, '_> {
    fn sync(&self, cancel: &CancelToken) -> Result<FolderSyncResult> {
        self.check(cancel)?;
        let session = self.vault.resume(&self.request)?;
        let lock = fs::open(
            session.0.data.join("folder-sync.lock"),
            OFlags::CREATE | OFlags::WRONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )
        .map_err(io)?;
        drop(session);
        fs::flock(&lock, FlockOperation::NonBlockingLockExclusive).map_err(io)?;
        #[cfg(test)]
        crate::tests::session_bound::cut("refresh");
        let r = self.vault.pull(&self.request, true, &|| {
            self.closed.check()?;
            cancel.check()
        })?;
        if r.rejected_records != 0 {
            return Err(conflict("folder sync refused after rejected log records"));
        }
        let _ = self.vault.resume(&self.request)?;
        let scan = ssync_format::random_id()?;
        self.db(|db| {
            db.execute_batch(CACHE)?;
            Ok(())
        })?;
        let mut result = FolderSyncResult::default();
        self.walk(&self.root, "", self.remote, &scan, cancel, &mut result)?;
        self.check(cancel)?;
        self.flush_scan(&scan)?;
        #[cfg(test)]
        crate::tests::session_bound::cut("reconcile");
        let mut after = String::new();
        loop {
            self.check(cancel)?;
            let row = self.db(|db| Ok(db.query_row(
                "SELECT path,stamp,hash,node,seq FROM folder_sync_files WHERE scope=? AND path>? AND scan!=? ORDER BY path LIMIT 1",
                params![self.scope, after, scan], tracked,
            ).optional()?))?;
            let Some(old) = row else { break };
            after.clone_from(&old.path);
            if !self.selection.includes(&old.path) || !self.absent(&old.path)? {
                continue;
            }
            match self.vault.node_source(&hex::encode(old.id)) {
                Err(SsyncError::NotFound) => (),
                Ok(src) if src.seq == old.seq => self.vault.folder_change_file(
                    &self.request,
                    old.id,
                    old.seq,
                    (self.remote, &old.path),
                    None,
                    || {
                        self.check(cancel)?;
                        if !self.absent(&old.path)? {
                            return Err(conflict("local file reappeared"));
                        }
                        Ok(())
                    },
                )?,
                Err(e) => return Err(e),
                Ok(_) => return Err(conflict("refusing to delete a remotely changed file")),
            }
            self.db(|db| {
                db.execute(
                    "DELETE FROM folder_sync_files WHERE scope=? AND path=?",
                    params![self.scope, old.path],
                )?;
                Ok(())
            })?;
            result.deleted += 1;
        }
        let mut before: Option<String> = None;
        loop {
            self.closed.check()?;
            cancel.check()?;
            let row: Option<(String, Id, u64)> = self.db(|db| Ok(db.query_row(
                "SELECT path,node,seq FROM folder_sync_dirs WHERE scope=? AND (?2 IS NULL OR path<?2) ORDER BY path DESC LIMIT 1",
                params![self.scope, before], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            ).optional()?))?;
            let Some((path, id, seq)) = row else { break };
            if self.selection.includes(&path) && self.absent(&path)? {
                let removed = self.vault.folder_remove_empty_dir(
                    &self.request,
                    id,
                    seq,
                    (self.remote, &path),
                    || {
                        self.check(cancel)?;
                        if !self.absent(&path)? {
                            return Err(conflict("local directory reappeared"));
                        }
                        Ok(())
                    },
                )?;
                if removed {
                    self.db(|db| {
                        db.execute(
                            "DELETE FROM folder_sync_dirs WHERE scope=? AND path=?",
                            params![self.scope, path],
                        )?;
                        Ok(())
                    })?;
                    result.directories_removed += 1;
                }
            }
            before = Some(path);
        }
        Ok(result)
    }

    fn db<T>(&self, use_db: impl FnOnce(&rusqlite::Connection) -> Result<T>) -> Result<T> {
        let _lane = self.vault.lane()?;
        use_db(&self.vault.resume(&self.request)?.db)
    }

    fn check(&self, cancel: &CancelToken) -> Result<()> {
        self.closed.check()?;
        cancel.check()?;
        drop(self.vault.resume(&self.request)?);
        if let Some(expected) = self.expected_root {
            self.check_root_identity(expected)?;
        }
        let current = File::from(fs::open(&self.root_path, DIR, Mode::empty()).map_err(io)?);
        if identity(&current.metadata()?) != identity(&self.root.metadata()?)
            || contains(current, self.private)?
        {
            return Err(conflict(
                "folder source was replaced or moved inside vault state",
            ));
        }
        Ok(())
    }

    fn absent(&self, path: &str) -> Result<bool> {
        self.prove_absent(path, false)
    }
    fn prove_absent(&self, path: &str, probing_rename: bool) -> Result<bool> {
        let mut dir = self.root.try_clone()?;
        let mut parts = path.split('/').peekable();
        let mut dirs = self.dirs.lock().unwrap();
        let mut prefix = String::new();
        while let Some(name) = parts.next() {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(name);
            let seen = dirs.get(&prefix);
            if seen == Some(&None) {
                return Ok(false);
            }
            if parts.peek().is_none() {
                return Ok(seen.is_none()
                    && matches!(
                        fs::statat(&dir, name, fs::AtFlags::SYMLINK_NOFOLLOW),
                        Err(Errno::NOENT)
                    ));
            }
            match open_child(&dir, name, DIR) {
                Ok(next) if seen == Some(&Some(identity(&next.metadata()?))) => dir = next,
                // A destination can precede the source parent in readdir order.
                // Pin its observed identity for the pre-append recheck too.
                Ok(next) if probing_rename && seen.is_none() => {
                    dirs.insert(prefix.clone(), Some(identity(&next.metadata()?)));
                    dir = next;
                }
                Err(Errno::NOENT) => return Ok(seen.is_none()),
                _ => return Ok(false),
            }
        }
        Ok(false)
    }

    fn check_file(&self, path: &str, expected: &[u8], cancel: &CancelToken) -> Result<()> {
        self.check(cancel)?;
        let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
        let dir = self.checked_dir(parent)?;
        let file = open_child(&dir, name, FILE).map_err(io)?;
        let metadata = file.metadata()?;
        if metadata.is_file() && stamp(&metadata) == expected {
            return Ok(());
        }
        Err(conflict("local file changed during folder sync"))
    }

    fn checked_dir(&self, path: &str) -> Result<File> {
        let mut fd = self.root.try_clone()?;
        let dirs = self.dirs.lock().unwrap();
        for (end, _) in path
            .match_indices('/')
            .chain(std::iter::once((path.len(), "")))
        {
            let prefix = &path[..end];
            if prefix.is_empty() {
                continue;
            }
            let name = prefix.rsplit('/').next().unwrap();
            fd = open_child(&fd, name, DIR).map_err(io)?;
            if dirs.get(prefix) != Some(&Some(identity(&fd.metadata()?))) {
                return Err(conflict("folder changed since scan"));
            }
        }
        Ok(fd)
    }
    fn remote_dir(
        &self,
        parent: Id,
        name: &str,
        path: &str,
        cancel: &CancelToken,
        result: &mut FolderSyncResult,
    ) -> Result<Id> {
        let parent = hex::encode(parent);
        let found = self.vault.lookup_exact_children(&parent, name)?;
        match found.as_slice() {
            [] => {
                let node = self.vault.create_folder_at(
                    &self.request,
                    parent,
                    name.into(),
                    Some((self.remote, path)),
                    || {
                        self.check(cancel)?;
                        self.checked_dir(path).map(drop)
                    },
                )?;
                let id = browse::parse(&node.id)?;
                let seq = self.vault.node_source(&node.id)?.seq;
                self.db(|db| { db.execute(
                    "INSERT INTO folder_sync_dirs VALUES(?,?,?,?) ON CONFLICT(scope,path) DO UPDATE SET node=excluded.node,seq=excluded.seq",
                    params![self.scope, path, id, seq],
                )?; Ok(()) })?;
                result.directories_created += 1;
                Ok(id)
            }
            [node] if node.kind == NodeKind::Dir => browse::parse(&node.id),
            _ => Err(conflict("ambiguous remote folder or file/folder collision")),
        }
    }

    fn walk(
        &self,
        dir: &File,
        prefix: &str,
        parent: Id,
        scan: &Id,
        cancel: &CancelToken,
        result: &mut FolderSyncResult,
    ) -> Result<()> {
        // Bound descriptor use even on malformed or extremely deep local trees.
        if prefix.bytes().filter(|&b| b == b'/').count() >= 128 {
            return Err(SsyncError::InvalidArgument(
                "folder source exceeds supported depth".into(),
            ));
        }
        let device = fs::fstat(dir).map_err(io)?.st_dev;
        for item in Dir::read_from(dir).map_err(io)? {
            self.closed.check()?;
            cancel.check()?;
            let item = item.map_err(io)?;
            let raw = item.file_name().to_bytes();
            if matches!(raw, b"." | b"..") {
                continue;
            }
            let name = OsStr::from_bytes(raw);
            let Some(name) = name.to_str() else { continue };
            let path = if prefix.is_empty() {
                name.into()
            } else {
                format!("{prefix}/{name}")
            };
            if self.selection.excluded(&path) {
                continue;
            }
            let unknown = || {
                self.dirs.lock().unwrap().insert(path.clone(), None);
            };
            let entry = match fs::statat(dir, name, fs::AtFlags::SYMLINK_NOFOLLOW) {
                Ok(entry) => entry,
                Err(Errno::ACCESS | Errno::PERM | Errno::NOENT) => {
                    unknown();
                    continue;
                }
                Err(e) => return Err(io(e)),
            };
            if entry.st_dev != device {
                unknown();
                continue;
            }
            match fs::FileType::from_raw_mode(entry.st_mode) {
                fs::FileType::Directory => {
                    if !self.selection.may_descend(&path) {
                        continue;
                    }
                    let next = match open_child(dir, name, DIR) {
                        Ok(fd) => fd,
                        Err(Errno::ACCESS | Errno::PERM | Errno::XDEV | Errno::NOENT) => {
                            unknown();
                            continue;
                        }
                        Err(e) => return Err(io(e)),
                    };
                    let id = identity(&next.metadata()?);
                    if id == self.private || id != (entry.st_dev as u64, entry.st_ino as u64) {
                        return Err(conflict("folder entry changed during scan"));
                    }
                    self.dirs.lock().unwrap().insert(path.clone(), Some(id));
                    let child = self.remote_dir(
                        parent,
                        &preflight::normalize(name)?,
                        &path,
                        cancel,
                        result,
                    )?;
                    self.walk(&next, &path, child, scan, cancel, result)?;
                }
                fs::FileType::RegularFile if self.selection.includes(&path) => {
                    let file = match open_child(dir, name, FILE) {
                        Ok(fd) => fd,
                        Err(Errno::ACCESS | Errno::PERM | Errno::XDEV | Errno::NOENT) => {
                            unknown();
                            continue;
                        }
                        Err(e) => return Err(io(e)),
                    };
                    let metadata = file.metadata()?;
                    if !metadata.is_file()
                        || identity(&metadata) != (entry.st_dev as u64, entry.st_ino as u64)
                    {
                        return Err(conflict("file entry changed during scan"));
                    }
                    self.file(
                        &path,
                        &preflight::normalize(name)?,
                        parent,
                        file,
                        &metadata,
                        scan,
                        cancel,
                        result,
                    )?;
                }
                _ => unknown(), // Never dereference symlinks or open devices, FIFOs or sockets.
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn file(
        &self,
        path: &str,
        name: &str,
        parent: Id,
        mut file: File,
        metadata: &Metadata,
        scan: &Id,
        cancel: &CancelToken,
        result: &mut FolderSyncResult,
    ) -> Result<()> {
        let observed = stamp(metadata);
        let old = self.db(|db| {
            Ok(db
                .prepare_cached(
                    "SELECT path,stamp,hash,node,seq FROM folder_sync_files WHERE scope=? AND path=?",
                )?
                .query_row(params![self.scope, path], tracked)
                .optional()?)
        })?;
        if old.as_ref().is_some_and(|old| old.stamp == observed) {
            let full = {
                let mut seen = self.seen.lock().unwrap();
                seen.push(path.to_owned());
                seen.len() >= SCAN_BATCH
            };
            if full {
                self.flush_scan(scan)?;
            }
            result.unchanged += 1;
            return Ok(());
        }
        let mut hasher = Zeroizing::new(blake3::Hasher::new());
        let mut buf = Zeroizing::new(vec![0; 256 * 1024]);
        loop {
            self.closed.check()?;
            cancel.check()?;
            let n = file.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        if stamp(&file.metadata()?) != observed {
            return Err(conflict("file changed while hashing"));
        }
        let hash = *hasher.finalize().as_bytes();
        if let Some(old) = &old
            && hash == old.hash
        {
            self.save(path, &observed, &hash, old.id, old.seq, scan, None)?;
            result.unchanged += 1;
            return Ok(());
        }
        let parent_text = hex::encode(parent);
        let found = self.vault.lookup_exact_children(&parent_text, name)?;
        let current = match found.as_slice() {
            [] => None,
            [node] if node.kind == NodeKind::File => Some(self.vault.node_source(&node.id)?),
            _ => return Err(conflict("ambiguous remote file or file/folder collision")),
        };
        let prior = if old.is_none() {
            self.rename_candidate(&observed, &hash, path)?
        } else {
            None
        };
        let pending: Option<Id> = self.db(|db| {
            Ok(db
                .query_row(
                    "SELECT node FROM folder_sync_pending WHERE scope=? AND path=?",
                    params![self.scope, path],
                    |r| r.get(0),
                )
                .optional()?)
        })?;
        let owned = old.as_ref().or(prior.as_ref()).map(|o| o.id).or(pending);
        // A matching authenticated publication can finish a previously
        // interrupted operation. Never adopt an unrelated existing file.
        let matching = current.as_ref().filter(|src| {
            Some(src.id) == owned && src.file.as_ref().is_some_and(|f| f.content_hash == hash)
        });
        let mut renamed_from = None;
        let validate = || self.check_file(path, &observed, cancel);
        let id = if let Some(src) = matching {
            renamed_from = prior.filter(|p| p.id == src.id).map(|p| p.path);
            src.id
        } else if let Some(old) = &old {
            if current
                .as_ref()
                .is_none_or(|src| src.id != old.id || src.seq != old.seq)
            {
                return Err(conflict(
                    "local edit conflicts with remote change or removal",
                ));
            }
            self.upload(
                parent_text,
                name,
                file,
                metadata,
                cancel,
                UploadBase {
                    node: Some((old.id, old.seq)),
                    new_id: None,
                    scope: (self.remote, path),
                    hash,
                    validate: &validate,
                },
            )?
        } else if let Some(src) = current.as_ref() {
            // If a prior add published this node but crashed before save(),
            // and no remote mutation has touched it since creation, resume by
            // uploading the newer local bytes on top of that creation seq.
            let untouched_pending = Some(src.id) == pending
                && self.db(|db| {
                    Ok(db
                        .prepare_cached("SELECT created FROM nodes WHERE id=? AND visible=1")?
                        .query_row([src.id], |r| r.get::<_, u64>(0))
                        .optional()?)
                })? == Some(src.seq);
            if !untouched_pending {
                return Err(conflict(
                    "local addition conflicts with existing remote file",
                ));
            }
            self.upload(
                parent_text,
                name,
                file,
                metadata,
                cancel,
                UploadBase {
                    node: Some((src.id, src.seq)),
                    new_id: None,
                    scope: (self.remote, path),
                    hash,
                    validate: &validate,
                },
            )?
        } else if let Some(prior) = prior {
            self.vault.folder_change_file(
                &self.request,
                prior.id,
                prior.seq,
                (self.remote, &prior.path),
                Some((parent, name, path)),
                || {
                    validate()?;
                    if !self.prove_absent(&prior.path, true)? {
                        return Err(conflict("local rename changed during sync"));
                    }
                    Ok(())
                },
            )?;
            renamed_from = Some(prior.path);
            prior.id
        } else {
            let id = if let Some(id) = pending {
                id
            } else {
                let id = ssync_format::random_id()?;
                self.db(|db| {
                    db.execute(
                        "INSERT INTO folder_sync_pending VALUES(?,?,?)",
                        params![self.scope, path, id],
                    )?;
                    Ok(())
                })?;
                id
            };
            self.upload(
                parent_text,
                name,
                file,
                metadata,
                cancel,
                UploadBase {
                    node: None,
                    new_id: Some(id),
                    scope: (self.remote, path),
                    hash,
                    validate: &validate,
                },
            )?
        };
        let published = self.vault.node_source(&hex::encode(id))?;
        if published.parent_id != parent
            || published.name != name
            || published
                .file
                .as_ref()
                .is_none_or(|f| f.content_hash != hash)
        {
            return Err(conflict("remote file changed during folder sync"));
        }
        self.save(
            path,
            &observed,
            &hash,
            id,
            published.seq,
            scan,
            renamed_from.as_deref(),
        )?;
        if renamed_from.is_some() {
            result.renamed += 1;
        } else if old.is_some() {
            result.edited += 1;
        } else {
            result.added += 1;
        }
        Ok(())
    }

    fn rename_candidate(
        &self,
        observed: &[u8],
        hash: &Hash,
        path: &str,
    ) -> Result<Option<Tracked>> {
        let candidates = self.db(|db| Ok(db.prepare_cached(
            "SELECT path,stamp,hash,node,seq FROM folder_sync_files WHERE scope=? AND substr(stamp,1,16)=? AND path!=? LIMIT 2",
        )?.query_map(params![self.scope, &observed[..16], path], tracked)?.collect::<rusqlite::Result<Vec<_>>>()?))?;
        match candidates.as_slice() {
            [old]
                if old.hash == *hash
                    && self.selection.includes(&old.path)
                    && self.prove_absent(&old.path, true)? => {}
            _ => return Ok(None),
        }
        Ok(candidates.into_iter().next())
    }

    #[allow(clippy::too_many_arguments)]
    fn upload(
        &self,
        parent_id: String,
        name: &str,
        file: File,
        metadata: &Metadata,
        cancel: &CancelToken,
        base: UploadBase<'_>,
    ) -> Result<Id> {
        self.check(cancel)?;
        let source = Source(file);
        let r = self.vault.upload_at(
            &self.request,
            UploadRequest {
                parent_id,
                name: name.into(),
                mime: "application/octet-stream".into(),
                size: metadata.len(),
                mtime_ms: metadata.mtime().saturating_mul(1000) + metadata.mtime_nsec() / 1_000_000,
                taken_at_ms: 0,
                width: 0,
                height: 0,
                duration_ms: 0,
                thumb: None,
                conflict_policy: ConflictPolicy::Overwrite,
            },
            &source,
            &source,
            cancel,
            Some(base),
        )?;
        browse::parse(&r.node.id)
    }

    fn flush_scan(&self, scan: &Id) -> Result<()> {
        let mut paths = {
            let mut seen = self.seen.lock().unwrap();
            if seen.is_empty() {
                return Ok(());
            }
            std::mem::take(&mut *seen)
        };
        paths.sort_unstable();
        self.db(|db| {
            let tx = db.unchecked_transaction()?;
            {
                let mut stmt = tx.prepare_cached(
                    "UPDATE folder_sync_files SET scan=? WHERE scope=? AND path=?",
                )?;
                for path in &paths {
                    stmt.execute(params![scan, self.scope, path])?;
                }
            }
            tx.commit()?;
            Ok(())
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn save(
        &self,
        path: &str,
        stamp: &[u8],
        hash: &Hash,
        id: Id,
        seq: u64,
        scan: &Id,
        renamed: Option<&str>,
    ) -> Result<()> {
        self.db(|db| {
            let tx = db.unchecked_transaction()?;
            if let Some(old) = renamed { tx.execute("DELETE FROM folder_sync_files WHERE scope=? AND path=?", params![self.scope, old])?; }
            tx.execute("INSERT INTO folder_sync_files VALUES(?,?,?,?,?,?,?) ON CONFLICT(scope,path) DO UPDATE SET stamp=excluded.stamp,hash=excluded.hash,node=excluded.node,seq=excluded.seq,scan=excluded.scan", params![self.scope, path, stamp, hash, id, seq, scan])?;
            tx.execute("DELETE FROM folder_sync_pending WHERE scope=? AND path=?", params![self.scope, path])?;
            tx.commit()?;
            Ok(())
        })
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
#[test]
fn live_mount_is_not_a_source_child() {
    let root = File::open("/").unwrap();
    // devfs on macOS; procfs on Linux. Do not enumerate the mounted tree.
    let name = if cfg!(target_os = "macos") {
        "dev"
    } else {
        "proc"
    };
    assert_eq!(open_child(&root, name, DIR).unwrap_err(), Errno::XDEV);
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::hooks::Wal;
    use ssync_format::{ROOT_ID, VaultHeader};
    use ssync_net::{CallKind, MemoryRemote, Remote};
    use std::sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    };

    fn test_vault(tmp: &Path) -> Vault {
        test_vault_with_remote(tmp).0
    }
    // Clones share the call counters, so a test can prove nothing was sent.
    fn test_vault_with_remote(tmp: &Path) -> (Vault, MemoryRemote) {
        let remote = MemoryRemote::new();
        let (h, _, rk) = VaultHeader::create("pw").unwrap();
        remote.create_vault(&h.to_json().unwrap()).unwrap();
        let v = Vault::open_with_remote(
            tmp.join("data").display().to_string(),
            tmp.join("cache").display().to_string(),
            Box::new(remote.clone()),
        )
        .unwrap();
        v.configure(
            "memory".into(),
            "0123456789abcdef0123456789abcdef".into(),
            "test".into(),
        )
        .unwrap();
        v.unlock_with_recovery_key(rk.to_text().to_string())
            .unwrap();
        (v, remote)
    }

    #[test]
    fn publish_gap_resumes_local_edit_without_overwriting_remote_edit() {
        let tmp = tempfile::tempdir().unwrap();
        let v = test_vault(tmp.path());
        let root = tmp.path().join("source");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("a"), b"first").unwrap();
        std::fs::write(root.join("b"), b"other").unwrap();
        let engine =
            FolderSyncEngine::open(&v, &root, &hex::encode(ROOT_ID), Selection::default()).unwrap();
        let r = engine.sync_once(&CancelToken::new()).unwrap();
        assert_eq!(r.added, 2);

        // Simulate kill after publication of `a`, before save() updated the cache.
        let id_a: Id = {
            let unlocked = v.unlocked().unwrap();
            let db = &unlocked.db;
            let (scope, id): (Vec<u8>, Id) = db
                .query_row(
                    "SELECT scope,node FROM folder_sync_files WHERE path='a'",
                    [],
                    |s| Ok((s.get(0)?, s.get(1)?)),
                )
                .unwrap();
            db.execute("DELETE FROM folder_sync_files WHERE path='a'", [])
                .unwrap();
            db.execute(
                "INSERT INTO folder_sync_pending VALUES(?,?,?)",
                params![scope, "a", id],
            )
            .unwrap();
            id
        };

        // Local edit before rerun must resume cleanly on top of our own creation seq.
        std::fs::write(root.join("a"), b"second").unwrap();
        let r1 = engine.sync_once(&CancelToken::new()).unwrap();
        assert_eq!((r1.added, r1.unchanged), (1, 1));
        assert_eq!(
            v.node_source(&hex::encode(id_a))
                .unwrap()
                .file
                .unwrap()
                .content_hash,
            *blake3::hash(b"second").as_bytes()
        );
        let pending_count: i64 = v
            .unlocked()
            .unwrap()
            .db
            .query_row("SELECT COUNT(*) FROM folder_sync_pending", [], |r| r.get(0))
            .unwrap();
        assert_eq!(pending_count, 0);

        let r2 = engine.sync_once(&CancelToken::new()).unwrap();
        assert_eq!((r2.added, r2.edited, r2.unchanged), (0, 0, 2));

        std::fs::write(root.join("c"), b"v1").unwrap();
        let r3 = engine.sync_once(&CancelToken::new()).unwrap();
        assert_eq!((r3.added, r3.unchanged), (1, 2));
        // Advance `c` remotely (a second write bumps seq > created).
        std::fs::write(root.join("c"), b"remote_v2").unwrap();
        let r4 = engine.sync_once(&CancelToken::new()).unwrap();
        assert_eq!((r4.edited, r4.unchanged), (1, 2));
        let id_c: Id = {
            let unlocked = v.unlocked().unwrap();
            let db = &unlocked.db;
            let (scope, id): (Vec<u8>, Id) = db
                .query_row(
                    "SELECT scope,node FROM folder_sync_files WHERE path='c'",
                    [],
                    |s| Ok((s.get(0)?, s.get(1)?)),
                )
                .unwrap();
            db.execute("DELETE FROM folder_sync_files WHERE path='c'", [])
                .unwrap();
            db.execute(
                "INSERT INTO folder_sync_pending VALUES(?,?,?)",
                params![scope, "c", id],
            )
            .unwrap();
            id
        };
        std::fs::write(root.join("c"), b"local_v2").unwrap();
        assert!(matches!(
            engine.sync_once(&CancelToken::new()),
            Err(SsyncError::Conflict(_))
        ));
        assert_eq!(
            v.node_source(&hex::encode(id_c))
                .unwrap()
                .file
                .unwrap()
                .content_hash,
            *blake3::hash(b"remote_v2").as_bytes()
        );
    }

    #[test]
    fn batched_scan_updates_bound_wal_commits_and_detect_deletions() {
        let tmp = tempfile::tempdir().unwrap();
        let v = test_vault(tmp.path());
        let root = tmp.path().join("source");
        std::fs::create_dir(&root).unwrap();
        let n = SCAN_BATCH + 2;
        for i in 0..n {
            std::fs::write(root.join(format!("f{i:03}.bin")), [b'x'; 32]).unwrap();
        }
        let engine =
            FolderSyncEngine::open(&v, &root, &hex::encode(ROOT_ID), Selection::default()).unwrap();
        let r1 = engine.sync_once(&CancelToken::new()).unwrap();
        assert_eq!(r1.added, n as u64);

        let commits = Arc::new(AtomicU64::new(0));
        let c = commits.clone();
        v.unlocked()
            .unwrap()
            .db
            .wal_hook(Some(move |_: &mut Wal, _: i32| {
                c.fetch_add(1, Ordering::Relaxed);
                Ok(())
            }))
            .unwrap();
        let r2 = engine.sync_once(&CancelToken::new()).unwrap();
        v.unlocked()
            .unwrap()
            .db
            .wal_hook(None::<fn(&mut Wal, i32) -> rusqlite::Result<()>>)
            .unwrap();
        assert_eq!(r2.unchanged, n as u64);
        let commits = commits.load(Ordering::Relaxed);
        let batches = n.div_ceil(SCAN_BATCH) as u64;
        assert!(
            (batches..=batches + 1).contains(&commits),
            "expected {batches} scan commits and at most one refresh commit, got {commits}"
        );

        // Verify batched scan tokens still allow reconcile to detect deletions.
        std::fs::remove_file(root.join("f000.bin")).unwrap();
        std::fs::remove_file(root.join("f015.bin")).unwrap();
        let r3 = engine.sync_once(&CancelToken::new()).unwrap();
        assert_eq!((r3.unchanged, r3.deleted), ((n - 2) as u64, 2));
        for name in ["f000.bin", "f015.bin"] {
            assert!(
                v.lookup_exact_children(&hex::encode(ROOT_ID), name)
                    .unwrap()
                    .is_empty()
            );
        }
        let r4 = engine.sync_once(&CancelToken::new()).unwrap();
        assert_eq!((r4.unchanged, r4.deleted), ((n - 2) as u64, 0));
    }

    // A caller enrolls a folder by pathname, as it does when the folder is chosen.
    fn enroll(path: &Path) -> RootIdentity {
        let m = std::fs::metadata(path).unwrap();
        RootIdentity {
            dev: m.dev(),
            ino: m.ino(),
        }
    }
    // What a pathname check reads: a fresh open of the name, then `fstat`.
    fn by_pathname(path: &Path) -> (u64, u64) {
        identity(
            &File::from(fs::open(path, DIR, Mode::empty()).unwrap())
                .metadata()
                .unwrap(),
        )
    }
    // The enrolled directory keeps its inode: it moves away instead of being
    // deleted, so a reused inode can never blur the two identities.
    fn replace(path: &Path, moved: &Path) {
        std::fs::rename(path, moved).unwrap();
        std::fs::create_dir(path).unwrap();
        std::fs::write(path.join("a"), b"replacement").unwrap();
    }
    fn bound<'a>(
        v: &'a Vault,
        root: &Path,
        expected: RootIdentity,
    ) -> Result<FolderSyncEngine<'a>> {
        FolderSyncEngine::open_with_root_identity(
            v,
            root,
            &hex::encode(ROOT_ID),
            Selection::default(),
            expected,
        )
    }

    #[test]
    fn expected_root_identity_matches_the_enrolled_root_and_syncs() {
        let tmp = tempfile::tempdir().unwrap();
        let v = test_vault(tmp.path());
        let root = tmp.path().join("source");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("a"), b"enrolled").unwrap();
        let enrolled = enroll(&root);
        let engine = bound(&v, &root, enrolled).unwrap();
        engine.check_root_identity(enrolled).unwrap();

        // A bound engine passes exactly as an unbound one does.
        let r = engine.sync_once(&CancelToken::new()).unwrap();
        assert_eq!(r.added, 1);
        let r = engine.sync_once(&CancelToken::new()).unwrap();
        assert_eq!(r.unchanged, 1);
        engine.check_root_identity(enrolled).unwrap();
    }

    #[test]
    fn pathname_check_is_not_fd_identity_after_replacement() {
        let tmp = tempfile::tempdir().unwrap();
        let (v, remote) = test_vault_with_remote(tmp.path());
        let root = tmp.path().join("source");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("a"), b"enrolled").unwrap();
        let enrolled = enroll(&root);
        let engine = bound(&v, &root, enrolled).unwrap();
        let held = identity(&engine.root.metadata().unwrap());
        assert_eq!(held, (enrolled.dev, enrolled.ino));

        replace(&root, &tmp.path().join("moved"));

        // The pathname now names another directory...
        let replacement = by_pathname(&root);
        assert_ne!(replacement, held);
        // ...while the descriptor this engine owns still is the enrolled root.
        engine.check_root_identity(enrolled).unwrap();
        assert!(matches!(
            engine.check_root_identity(RootIdentity {
                dev: replacement.0,
                ino: replacement.1
            }),
            Err(SsyncError::Conflict(_))
        ));

        // Its name is gone, so the pass still refuses before any remote mutation.
        assert!(matches!(
            engine.sync_once(&CancelToken::new()),
            Err(SsyncError::Conflict(_))
        ));
        assert_eq!(remote.call_count(CallKind::AppendLog), 0);
    }

    #[test]
    fn expected_root_identity_refuses_a_replaced_root_before_any_remote_mutation() {
        let tmp = tempfile::tempdir().unwrap();
        let (v, remote) = test_vault_with_remote(tmp.path());
        let root = tmp.path().join("source");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("a"), b"enrolled").unwrap();
        // The pathname check held when the folder was enrolled.
        let enrolled = enroll(&root);
        replace(&root, &tmp.path().join("moved"));

        // The descriptor an engine opens here is the replacement, not the
        // enrolled directory: refuse before the engine exists.
        assert!(matches!(
            bound(&v, &root, enrolled),
            Err(SsyncError::Conflict(_))
        ));
        assert_eq!(remote.call_count(CallKind::AppendLog), 0);

        // The unbound constructor still takes whatever the name leads to...
        let engine =
            FolderSyncEngine::open(&v, &root, &hex::encode(ROOT_ID), Selection::default()).unwrap();
        let held = identity(&engine.root.metadata().unwrap());
        assert_ne!(held, (enrolled.dev, enrolled.ino));
        // ...which the check reports before anything is sent.
        assert!(matches!(
            engine.check_root_identity(enrolled),
            Err(SsyncError::Conflict(_))
        ));
        engine
            .check_root_identity(RootIdentity {
                dev: held.0,
                ino: held.1,
            })
            .unwrap();
        assert_eq!(remote.call_count(CallKind::AppendLog), 0);
        assert!(
            v.lookup_exact_children(&hex::encode(ROOT_ID), "a")
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn stale_expected_root_identity_never_reaches_sync_or_remote_mutation() {
        let tmp = tempfile::tempdir().unwrap();
        let (v, remote) = test_vault_with_remote(tmp.path());
        let root = tmp.path().join("source");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("a"), b"enrolled").unwrap();
        let enrolled = enroll(&root);
        let mut engine = bound(&v, &root, enrolled).unwrap();
        // A held descriptor keeps its identity, so no public call can leave an
        // engine bound to another directory. Force one to pin the gate.
        engine.expected_root = Some(RootIdentity {
            dev: !enrolled.dev,
            ino: !enrolled.ino,
        });
        assert!(matches!(
            engine.sync_once(&CancelToken::new()),
            Err(SsyncError::Conflict(_))
        ));
        assert_eq!(remote.call_count(CallKind::AppendLog), 0);
        // The pass stopped before it staged anything locally either.
        let tables: i64 = v
            .unlocked()
            .unwrap()
            .db
            .query_row(
                "SELECT count(*) FROM sqlite_schema WHERE name LIKE 'folder_sync%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tables, 0);
    }
}
