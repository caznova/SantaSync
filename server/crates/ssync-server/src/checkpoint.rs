//! Opt-in checkpoint cache (`PUT`/`GET /v1/checkpoint`). One latest slot of
//! opaque ciphertext, published by a compare-and-swap on the ciphertext hash
//! with a monotonically non-decreasing checkpoint seq. Stored outside the
//! journal in `checkpoints/` as a single checked tuple+body object, streamed to
//! same-FS private staging, capped, synced, read back, then published by atomic
//! rename + directory sync. The sidecar directories and the staged candidate
//! are pinned by descriptor at open/verification and revalidated in every
//! publication turn, so a namespace or candidate whose identity changed
//! mid-flight refuses as damage instead of publishing. The sidecar namespace
//! is under explicit trusted exclusive ownership (ownership.rs): both
//! directories must be owned by the server's effective identity and writable
//! by no other principal — through the mode bits and through every platform
//! mechanism that can grant others write access beyond them (macOS ACLs,
//! ownership-ignoring mounts, ACL-rich filesystems), all re-verified on the
//! pinned descriptors — enforced at open — an unsafe root is rejected
//! before any use — and re-checked at the final boundary of every namespace
//! mutation, so within that invariant each name-based rename/unlink is bound
//! to the verified inode. A reader sees the old
//! or the complete new object, never a partially accepted tuple. No checkpoint
//! failure touches the journal.

use std::{
    collections::HashMap,
    fs::{self, File},
    io::{self, Read, Seek, Write},
    os::unix::fs::{FileExt, MetadataExt},
    path::{Path, PathBuf},
    sync::{
        Mutex, RwLock,
        atomic::{AtomicU64, Ordering},
    },
};

use anyhow::{Context, ensure};

use crate::{readback::Receipt, spool::Spool};

/// Exact wire bounds: 1..=16 MiB of opaque ciphertext.
pub(crate) const MIN: u64 = 1;
pub(crate) const MAX: u64 = 16 * 1024 * 1024;

const MAGIC: &[u8; 8] = b"SSYNCCH3";
// magic(8) + seq(8) + vault_etag(32) + prefix(32) + etag(32) + body_len(8) + tuple_digest(32)
const HDR: usize = 8 + 8 + 32 + 32 + 32 + 8 + 32;

pub(crate) fn peak_allocation(length: u64) -> io::Result<u64> {
    length
        .checked_mul(2)
        .and_then(|n| n.checked_add(HDR as u64))
        .ok_or_else(|| io::ErrorKind::StorageFull.into())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Bindings {
    pub(crate) seq: u64,
    pub(crate) vault_etag: [u8; 32],
    pub(crate) prefix: [u8; 32],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Slot {
    pub(crate) bindings: Bindings,
    /// BLAKE3 of the ciphertext; the wire `ETag` and the CAS token.
    pub(crate) etag: [u8; 32],
    pub(crate) body_len: u64,
    /// On-disk checksum over the full tuple and body (distinct from `etag`).
    pub(crate) tuple_digest: [u8; 32],
}

fn tuple_digest(
    seq: u64,
    vault_etag: &[u8; 32],
    prefix: &[u8; 32],
    etag: &[u8; 32],
    body_len: u64,
    body: &[u8],
) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(b"ssync/checkpoint-tuple/1");
    h.update(&seq.to_be_bytes());
    h.update(vault_etag);
    h.update(prefix);
    h.update(etag);
    h.update(&body_len.to_be_bytes());
    h.update(body);
    *h.finalize().as_bytes()
}

/// Seed the tuple digest with everything that precedes the streamed body.
fn tuple_prefix(
    seq: u64,
    vault_etag: &[u8; 32],
    prefix: &[u8; 32],
    etag: &[u8; 32],
    body_len: u64,
) -> blake3::Hasher {
    let mut h = blake3::Hasher::new();
    h.update(b"ssync/checkpoint-tuple/1");
    h.update(&seq.to_be_bytes());
    h.update(vault_etag);
    h.update(prefix);
    h.update(etag);
    h.update(&body_len.to_be_bytes());
    h
}

/// Copy a spooled body into `to` with one bounded buffer, feeding the tuple
/// digest incrementally. Never materializes more than one chunk of body.
fn stream(from: &mut dyn Read, to: &mut File, tuple: &mut blake3::Hasher) -> io::Result<u64> {
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = match from.read(&mut buf) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            read => read?,
        };
        if n == 0 {
            return Ok(total);
        }
        to.write_all(&buf[..n])?;
        tuple.update(&buf[..n]);
        total += n as u64;
    }
}

/// A spooled checkpoint body. Streaming over it never materializes the body:
/// small uploads stay a cursor, larger ones are read back through the spool
/// file descriptor written by the receive path.
enum Source {
    Bytes(io::Cursor<Vec<u8>>),
    File(File, Receipt),
}

impl From<Spool> for Source {
    fn from(spool: Spool) -> Self {
        match spool {
            Spool::Small(v) => Self::Bytes(io::Cursor::new(v)),
            Spool::File(f, receipt) => Self::File(f, receipt),
        }
    }
}

impl Source {
    fn len(&self) -> u64 {
        match self {
            Self::Bytes(v) => v.get_ref().len() as u64,
            Self::File(_, receipt) => receipt.length,
        }
    }

    fn rewind(&mut self) -> io::Result<()> {
        match self {
            Self::Bytes(v) => v.rewind().map(drop),
            Self::File(f, _) => f.rewind().map(drop),
        }
    }

    /// Hash the whole body with a bounded buffer and re-verify the receive
    /// receipt for a spooled file, so bytes rewritten after admission are
    /// caught before staging begins.
    fn digest(&mut self) -> io::Result<(u64, [u8; 32])> {
        self.rewind()?;
        let receipt = Receipt::copy(&mut *self, io::sink())?;
        let mismatch = matches!(self, Self::File(_, expected) if receipt != *expected);
        if mismatch {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "upload spool changed after receipt",
            ));
        }
        Ok((receipt.length, *receipt.hash.as_bytes()))
    }
}

impl Read for Source {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Bytes(v) => v.read(buf),
            Self::File(f, _) => f.read(buf),
        }
    }
}

/// One private staging file per attempt: unique names need no locks, and a
/// cancelled or failed attempt removes exactly its own file. After a commit
/// the name is gone, so the drop-time removal is a harmless no-op.
static STAGE_SEQ: AtomicU64 = AtomicU64::new(0);

// Deterministic final-boundary hook for tests: fired inside the fenced
// publication turn and the cleanup path after every validation and before
// the namespace mutation (the publish rename or the cleanup unlink), so a
// test can change the namespace inside the final interval — the window
// that name-based syscalls leave between validation and mutation — and
// exercise the final-boundary gate that runs immediately before the
// syscall. Compiled out of production builds. Thread-local so parallel
// tests never share state (same pattern and rationale as the blobs.rs
// writer hook).
#[cfg(test)]
type BoundaryHook = Box<dyn Fn(&str) + Send>;

#[cfg(test)]
thread_local! {
    static BOUNDARY_HOOK: std::cell::RefCell<Option<BoundaryHook>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn boundary_point(stage: &'static str) {
    BOUNDARY_HOOK.with(|hook| {
        if let Some(hook) = hook.borrow().as_ref() {
            hook(stage);
        }
    });
}

#[cfg(not(test))]
fn boundary_point(stage: &'static str) {
    let _ = stage;
}

/// Installs a boundary hook for the current thread; dropped even on panic.
#[cfg(test)]
struct BoundaryHookGuard;

#[cfg(test)]
impl Drop for BoundaryHookGuard {
    fn drop(&mut self) {
        BOUNDARY_HOOK.with(|hook| *hook.borrow_mut() = None);
    }
}

#[cfg(test)]
fn install_boundary_hook(hook: BoundaryHook) -> BoundaryHookGuard {
    BOUNDARY_HOOK.with(|slot| *slot.borrow_mut() = Some(hook));
    BoundaryHookGuard
}

/// A fsynced, read-back-verified candidate slot awaiting its fenced rename.
/// The candidate is pinned by descriptor: `file` holds the exact inode that
/// was verified, and `staging` a descriptor of the private directory it was
/// created in. Publication and cleanup are anchored to these descriptors —
/// the open file itself is the identity token compared against the live
/// namespace — never to a re-resolved path.
pub(crate) struct Staged {
    /// The staged path, kept for tests to observe the live entry; production
    /// steps anchor to the pinned descriptors and the name only.
    #[cfg_attr(not(test), allow(dead_code))]
    path: PathBuf,
    name: String,
    slot: Slot,
    /// The verified staged inode itself, held open from creation.
    file: File,
    /// The pinned staging directory the candidate was created in.
    staging: File,
    pub(crate) reservation: Option<crate::space::Reservation>,
}

impl Drop for Staged {
    fn drop(&mut self) {
        // Every failure and cancellation path lands here; a committed stage
        // was renamed away, so this finds nothing to remove. The unlink is
        // identity-guarded and gated: only the exact verified inode is
        // removed, only while the staged name still resolves to it,
        // no-follow, in the pinned staging directory, and only while that
        // directory still satisfies the exclusive-ownership invariant. A
        // swapped-in entry is foreign and is never touched; a namespace that
        // stopped being exclusively owned refuses the removal entirely and
        // leaves the candidate in place as evidence.
        if let Err(e) = self.cleanup() {
            diagnostic!("checkpoint staging cleanup refused: {e:#}");
        }
    }
}

impl Staged {
    fn cleanup(&self) -> anyhow::Result<()> {
        let pinned = rustix::fs::fstat(&self.file).map_err(io::Error::from)?;
        let live = match rustix::fs::statat(
            &self.staging,
            self.name.as_str(),
            rustix::fs::AtFlags::SYMLINK_NOFOLLOW,
        ) {
            Ok(live) => live,
            // The name is gone: a committed stage was renamed away and
            // there is nothing to remove.
            Err(_) => return Ok(()),
        };
        if rustix::fs::FileType::from_raw_mode(live.st_mode) != rustix::fs::FileType::RegularFile
            || identity_of(&live) != identity_of(&pinned)
        {
            // A swapped-in entry is foreign and is never touched.
            return Ok(());
        }
        // Final boundary (M03): the gate below runs as the last validation
        // immediately before the unlink, after the identity check above.
        // The residual interval between gate and syscall is covered by the
        // exclusive-ownership invariant (ownership.rs): no untrusted
        // principal can replace the entry inside an exclusively owned
        // staging directory — the invariant re-checked here on the pinned
        // descriptor including the platform's ACL and mount semantics.
        boundary_point("before_cleanup_unlink");
        crate::ownership::ensure_exclusive_fd(&self.staging)?;
        anyhow::ensure!(
            entry_matches(&self.staging, &self.name, &self.file)?,
            "checkpoint staging entry changed at the final boundary"
        );
        rustix::fs::unlinkat(
            &self.staging,
            self.name.as_str(),
            rustix::fs::AtFlags::empty(),
        )
        .map_err(io::Error::from)?;
        Ok(())
    }
}

/// The staged name must resolve, no-follow, in the given staging directory
/// to the exact verified inode held open in `verified`. Used as the entry
/// identity check of the publication turn and again as the final-boundary
/// gate immediately before each namespace mutation.
fn entry_matches(staging: &File, name: &str, verified: &File) -> anyhow::Result<bool> {
    let live = rustix::fs::statat(staging, name, rustix::fs::AtFlags::SYMLINK_NOFOLLOW)
        .map_err(io::Error::from)?;
    let pinned = rustix::fs::fstat(verified).map_err(io::Error::from)?;
    Ok(
        rustix::fs::FileType::from_raw_mode(live.st_mode) == rustix::fs::FileType::RegularFile
            && identity_of(&live) == identity_of(&pinned),
    )
}

#[derive(Debug)]
pub(crate) enum PutOutcome {
    Created(Slot),
    Replaced(Slot),
}

#[derive(Debug)]
pub(crate) enum CheckpointError {
    OutOfRange(&'static str),
    BadSeq(&'static str),
    Precondition(&'static str),
    Damage(anyhow::Error),
}

impl From<anyhow::Error> for CheckpointError {
    fn from(e: anyhow::Error) -> Self {
        Self::Damage(e)
    }
}

impl From<std::io::Error> for CheckpointError {
    fn from(e: std::io::Error) -> Self {
        Self::Damage(e.into())
    }
}

pub(crate) struct CheckpointStore {
    root: PathBuf,
    /// Pinned `checkpoints/` descriptor (absent for a disabled store).
    root_pin: Option<DirPin>,
    /// Pinned `checkpoints/.staging` descriptor (absent for a disabled store).
    staging_pin: Option<DirPin>,
    publish: Mutex<()>,
    current: RwLock<Option<Slot>>,
    seen_etags: Mutex<HashMap<[u8; 32], Bindings>>,
}

impl CheckpointStore {
    /// A store for a server with checkpoint support disabled. It never
    /// touches the data directory: a default startup must leave the on-disk
    /// layout unchanged (no `checkpoints/` entry).
    pub(crate) fn disabled() -> Self {
        Self {
            root: PathBuf::new(),
            root_pin: None,
            staging_pin: None,
            publish: Mutex::new(()),
            current: RwLock::new(None),
            seen_etags: Mutex::new(HashMap::new()),
        }
    }

    pub(crate) fn open(root: PathBuf) -> anyhow::Result<Self> {
        // The sidecar root must be a real directory, never a symlinked
        // alias for storage the server does not own.
        match fs::symlink_metadata(&root) {
            Ok(m) => ensure!(m.is_dir(), "invalid checkpoints entry"),
            Err(e) if e.kind() == io::ErrorKind::NotFound => create_owner_dir(&root)?,
            Err(e) => return Err(e.into()),
        }
        // Reject unsafe roots before use: the exclusive-ownership invariant
        // (ownership.rs) must hold before anything under this namespace is
        // created, cleaned or written — the cleanup below and every later
        // mutation would otherwise run in a namespace an untrusted writer
        // could shape.
        crate::ownership::ensure_exclusive_dir(&root).context("unsafe checkpoints root")?;
        prepare_staging(&root)?;
        // Pin both directories after full validation: every later stage,
        // publication and cleanup is anchored to these descriptors, and a
        // namespace that no longer matches their identity refuses instead
        // of being written.
        let root_pin = DirPin::open(&root)?;
        let staging_pin = DirPin::open(&root.join(".staging"))?;
        // Clean up any orphan private staging files from a prior crash;
        // owned names only, never following links (see prepare_staging).
        let current = match load(&root) {
            Ok(opt) => opt.map(|(slot, _)| slot),
            // A damaged slot is an optional cache, not a vault failure:
            // quarantine the object as evidence, serve absent, and let the
            // next publisher re-establish it. A GET answers 404 until then.
            Err(e) => {
                let detail = match &e {
                    CheckpointError::Damage(inner) => format!("{inner:#}"),
                    other => format!("{other:?}"),
                };
                quarantine(&root.join("current"), &detail);
                None
            }
        };
        let mut seen = HashMap::new();
        if let Some(ref s) = current {
            seen.insert(s.etag, s.bindings.clone());
        }
        Ok(Self {
            root,
            root_pin: Some(root_pin),
            staging_pin: Some(staging_pin),
            publish: Mutex::new(()),
            current: RwLock::new(current),
            seen_etags: Mutex::new(seen),
        })
    }

    /// Revalidation before every stage and every publication: the pinned
    /// sidecar root and its staging child must still be the exact directories
    /// pinned at open (which fully validated device and mount). A missing,
    /// swapped, symlinked or non-directory entry refuses as damage before any
    /// byte is staged or published.
    fn validate_pins(&self) -> Result<(&DirPin, &DirPin), CheckpointError> {
        let disabled = || {
            CheckpointError::Damage(anyhow::anyhow!(
                "checkpoint store is disabled and has no pinned directories"
            ))
        };
        let root = self.root_pin.as_ref().ok_or_else(disabled)?;
        let staging = self.staging_pin.as_ref().ok_or_else(disabled)?;
        root.validate(&self.root)?;
        staging.validate(&self.root.join(".staging"))?;
        Ok((root, staging))
    }

    /// Current slot and its exact body bytes, read as one consistent snapshot.
    /// Returns `Ok(None)` before initialization, `Err(Damage)` on corruption.
    pub(crate) fn get(&self) -> Result<Option<(Slot, Vec<u8>)>, CheckpointError> {
        let has_mem = self.current.read().unwrap().is_some();
        let disk = load(&self.root)?;
        if has_mem && disk.is_none() {
            return Err(CheckpointError::Damage(anyhow::anyhow!(
                "checkpoint slot missing on disk"
            )));
        }
        Ok(disk)
    }

    pub(crate) fn present(&self) -> bool {
        self.current.read().unwrap().is_some()
    }

    /// Cheap pre-check before buffering body bytes.
    pub(crate) fn precheck(
        &self,
        expected: Option<[u8; 32]>,
        bindings: &Bindings,
        vault_etag_now: [u8; 32],
        head: u64,
    ) -> Result<(), CheckpointError> {
        if bindings.seq == 0 {
            return Err(CheckpointError::BadSeq("checkpoint seq must be >= 1"));
        }
        if bindings.seq > head {
            return Err(CheckpointError::BadSeq("checkpoint seq beyond log head"));
        }
        if bindings.vault_etag != vault_etag_now {
            return Err(CheckpointError::Precondition(
                "checkpoint vault ETag does not match stored header",
            ));
        }
        let current = self.current.read().unwrap().clone();
        match (&current, expected) {
            (Some(_), None) => Err(CheckpointError::Precondition(
                "checkpoint already exists for If-None-Match: *",
            )),
            (Some(cur), Some(want)) => {
                if cur.etag != want {
                    return Err(CheckpointError::Precondition(
                        "If-Match token does not match current checkpoint",
                    ));
                }
                if bindings.seq < cur.bindings.seq {
                    return Err(CheckpointError::Precondition(
                        "checkpoint seq must not regress",
                    ));
                }
                Ok(())
            }
            (None, Some(_)) => Err(CheckpointError::Precondition(
                "no checkpoint exists for If-Match",
            )),
            (None, None) => Ok(()),
        }
    }

    /// Stage one publication attempt without deciding anything: stream the
    /// spooled body into private same-filesystem staging with bounded
    /// buffers, fsync the file, and read it back with a streaming digest
    /// check before any publish decision. No step materializes the body.
    /// CAS conditions are pre-checked cheaply here; `commit` re-checks them
    /// in the fenced publication turn.
    pub(crate) fn stage(
        &self,
        payload: Spool,
        expected: Option<[u8; 32]>,
        bindings: Bindings,
        vault_etag_now: [u8; 32],
        head: u64,
    ) -> Result<Staged, CheckpointError> {
        let mut source = Source::from(payload);
        let body_len = source.len();
        if !(MIN..=MAX).contains(&body_len) {
            return Err(CheckpointError::OutOfRange(
                "checkpoint body out of range (1..=16 MiB)",
            ));
        }
        if bindings.seq == 0 {
            return Err(CheckpointError::BadSeq("checkpoint seq must be >= 1"));
        }
        if bindings.seq > head {
            return Err(CheckpointError::BadSeq("checkpoint seq beyond log head"));
        }
        if bindings.vault_etag != vault_etag_now {
            return Err(CheckpointError::Precondition(
                "checkpoint vault ETag does not match stored header",
            ));
        }
        self.precheck(expected, &bindings, vault_etag_now, head)?;

        // Learn the etag the header must carry with a bounded streaming hash;
        // for a spooled file this also re-verifies the receive receipt.
        let (hashed_len, etag) = source.digest()?;
        if hashed_len != body_len {
            return Err(CheckpointError::Damage(anyhow::anyhow!(
                "upload spool changed after receipt"
            )));
        }
        // Revalidate the pinned sidecar namespace in the live tree, then
        // create the private candidate inside the pinned staging directory
        // itself: the write is anchored to the descriptor pinned at open,
        // never to a re-resolved path.
        let (_root_pin, staging_pin) = self.validate_pins()?;
        let name = format!(".stage-{:016x}", STAGE_SEQ.fetch_add(1, Ordering::Relaxed));
        let path = self.root.join(".staging").join(&name);
        let fd = rustix::fs::openat(
            &staging_pin.dir,
            name.as_str(),
            rustix::fs::OFlags::RDWR
                | rustix::fs::OFlags::CREATE
                | rustix::fs::OFlags::EXCL
                | rustix::fs::OFlags::NOFOLLOW,
            rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR,
        )
        .map_err(io::Error::from)
        .context("checkpoint staging")?;
        let mut file = File::from(fd);
        // Header first, tuple digest patched in place after the streamed
        // body: the on-disk layout is unchanged.
        file.write_all(MAGIC)?;
        file.write_all(&bindings.seq.to_be_bytes())?;
        file.write_all(&bindings.vault_etag)?;
        file.write_all(&bindings.prefix)?;
        file.write_all(&etag)?;
        file.write_all(&body_len.to_be_bytes())?;
        file.write_all(&[0u8; 32])?;
        let mut tuple = tuple_prefix(
            bindings.seq,
            &bindings.vault_etag,
            &bindings.prefix,
            &etag,
            body_len,
        );
        source.rewind()?;
        let written =
            stream(&mut source, &mut file, &mut tuple).context("checkpoint staging write")?;
        if written != body_len {
            return Err(CheckpointError::Damage(anyhow::anyhow!(
                "upload spool changed after receipt"
            )));
        }
        let tuple_digest = *tuple.finalize().as_bytes();
        file.write_all_at(&tuple_digest, 120)?;
        file.sync_all()?;
        // Read back the exact staged inode through its pinned descriptor
        // with a streaming digest check: the bytes verified here are the
        // inode the publication renames, and the only full-body buffers
        // ever allocated belong to GET replies.
        let verified = digest_descriptor(&mut file)?;
        let slot = Slot {
            bindings,
            etag,
            body_len,
            tuple_digest,
        };
        if verified != slot {
            return Err(CheckpointError::Damage(anyhow::anyhow!(
                "checkpoint staging mismatch"
            )));
        }
        Ok(Staged {
            path,
            name,
            slot,
            file,
            staging: staging_pin.dir.try_clone()?,
            reservation: None,
        })
    }

    /// The fenced publication turn, on the journal worker: re-check every
    /// CAS condition, rename the staged file into place, sync the directory,
    /// and only then publish to memory. Consumes the stage; every failure
    /// path removes the staged file via its drop guard.
    pub(crate) fn commit(
        &self,
        expected: Option<[u8; 32]>,
        bindings: Bindings,
        vault_etag_now: [u8; 32],
        head: u64,
        staged: Staged,
    ) -> Result<PutOutcome, CheckpointError> {
        if bindings.seq == 0 {
            return Err(CheckpointError::BadSeq("checkpoint seq must be >= 1"));
        }
        if bindings.seq > head {
            return Err(CheckpointError::BadSeq("checkpoint seq beyond log head"));
        }
        if bindings.vault_etag != vault_etag_now {
            return Err(CheckpointError::Precondition(
                "checkpoint vault ETag does not match stored header",
            ));
        }
        let _turn = self.publish.lock().unwrap();
        let slot = staged.slot.clone();
        {
            let current = self.current.read().unwrap().clone();
            match (&current, expected) {
                (Some(_), None) => {
                    return Err(CheckpointError::Precondition(
                        "checkpoint already exists for If-None-Match: *",
                    ));
                }
                (Some(cur), Some(want)) => {
                    if cur.etag != want {
                        return Err(CheckpointError::Precondition(
                            "If-Match token does not match current checkpoint",
                        ));
                    }
                    if bindings.seq < cur.bindings.seq {
                        return Err(CheckpointError::Precondition(
                            "checkpoint seq must not regress",
                        ));
                    }
                    if slot.etag == cur.etag && bindings != cur.bindings {
                        return Err(CheckpointError::Precondition(
                            "checkpoint metadata is immutable for a given ciphertext",
                        ));
                    }
                }
                (None, Some(_)) => {
                    return Err(CheckpointError::Precondition(
                        "no checkpoint exists for If-Match",
                    ));
                }
                (None, None) => {}
            }
            if let Some(prev) = self.seen_etags.lock().unwrap().get(&slot.etag)
                && *prev != bindings
            {
                return Err(CheckpointError::Precondition(
                    "checkpoint metadata is immutable for a given ciphertext",
                ));
            }
        }
        // The publication turn itself revalidates the pinned namespace: the
        // sidecar root and its staging child must still be the directories
        // pinned at open, and the staged name must still resolve, no-follow,
        // to the exact inode that was verified. A swapped directory or a
        // swapped candidate refuses here, before anything is renamed, and
        // the previously published slot is retained untouched.
        let (root_pin, staging_pin) = self.validate_pins()?;
        if !entry_matches(&staging_pin.dir, staged.name.as_str(), &staged.file)
            .context("checkpoint staging lookup")?
        {
            return Err(CheckpointError::Damage(anyhow::anyhow!(
                "checkpoint staging identity changed after verification"
            )));
        }
        // Final boundary (M03): everything a validation can decide has been
        // decided; the remaining interval to the rename is covered by the
        // exclusive-ownership invariant (ownership.rs). The gate below is
        // the last validation immediately before the syscall: it re-checks
        // that invariant on both pinned directories and the staged name
        // against the verified inode, so a change that lands anywhere in
        // the interval after the validation above refuses here, before any
        // entry is renamed, with the previous slot retained byte for byte.
        boundary_point("before_publish_rename");
        root_pin.ownership()?;
        staging_pin.ownership()?;
        if !entry_matches(&staging_pin.dir, staged.name.as_str(), &staged.file)? {
            return Err(CheckpointError::Damage(anyhow::anyhow!(
                "checkpoint staging identity changed at the final boundary"
            )));
        }
        // Publish by descriptor: rename the verified candidate into the
        // pinned sidecar root as `current`, then sync the pinned directory.
        rustix::fs::renameat(
            &staging_pin.dir,
            staged.name.as_str(),
            &root_pin.dir,
            "current",
        )
        .map_err(io::Error::from)
        .context("checkpoint publish")?;
        if let Err(e) = root_pin.dir.sync_all() {
            if let Ok(Some((on_disk, _))) = load(&self.root) {
                *self.current.write().unwrap() = Some(on_disk);
            }
            return Err(e.into());
        }
        self.seen_etags
            .lock()
            .unwrap()
            .insert(slot.etag, slot.bindings.clone());
        self.current.write().unwrap().replace(slot.clone());
        Ok(if expected.is_none() {
            PutOutcome::Created(slot)
        } else {
            PutOutcome::Replaced(slot)
        })
    }

    /// Single-attempt convenience path with the same observable outcome as
    /// stage followed by commit in one turn; used by unit tests.
    #[cfg(test)]
    pub(crate) fn put(
        &self,
        expected: Option<[u8; 32]>,
        bindings: Bindings,
        vault_etag_now: [u8; 32],
        head: u64,
        body: Vec<u8>,
    ) -> Result<PutOutcome, CheckpointError> {
        let staged = self.stage(
            Spool::Small(body),
            expected,
            bindings.clone(),
            vault_etag_now,
            head,
        )?;
        self.commit(expected, bindings, vault_etag_now, head, staged)
    }
}

/// The on-disk object for a slot (see `load_file`).
pub(crate) fn encode(b: &Bindings, body: &[u8]) -> Vec<u8> {
    let etag = *blake3::hash(body).as_bytes();
    let len = body.len() as u64;
    let mut out = Vec::with_capacity(HDR + body.len());
    out.extend(MAGIC);
    out.extend(b.seq.to_be_bytes());
    out.extend(b.vault_etag);
    out.extend(b.prefix);
    out.extend(etag);
    out.extend(len.to_be_bytes());
    out.extend(tuple_digest(
        b.seq,
        &b.vault_etag,
        &b.prefix,
        &etag,
        len,
        body,
    ));
    out.extend(body);
    out
}

/// The verified current slot of an exclusively held or live data directory.
pub(crate) fn current(data: &Path) -> anyhow::Result<Option<(Slot, Vec<u8>)>> {
    load_file(&data.join("checkpoints/current"))
}

/// Install an encoded slot into a data directory that no server is using.
pub(crate) fn install(data: &Path, object: &[u8]) -> anyhow::Result<()> {
    let root = data.join("checkpoints");
    drop(CheckpointStore::open(root.clone())?);
    let mut staged = tempfile::Builder::new()
        .prefix(".stage-")
        .tempfile_in(root.join(".staging"))?;
    staged.write_all(object)?;
    staged.as_file().sync_all()?;
    verify_file(staged.path())?;
    staged.persist(root.join("current"))?;
    sync_dir(&root)?;
    Ok(())
}

pub(crate) fn verify_file(path: &Path) -> anyhow::Result<()> {
    let _ = load_file(path)?.ok_or_else(|| anyhow::anyhow!("checkpoint missing"))?;
    Ok(())
}

/// Validate and prepare the private staging directory. `.staging` must be a
/// real directory on the same filesystem (and, on Linux, the same mount) as
/// the sidecar root, or the atomic publish rename could not be guaranteed.
/// Startup cleanup removes only owned regular staging files from a crash;
/// symlinks, directories and foreign names are never followed or descended.
fn prepare_staging(root: &Path) -> anyhow::Result<()> {
    let staged = root.join(".staging");
    match fs::symlink_metadata(&staged) {
        Ok(m) => ensure!(m.is_dir(), "invalid checkpoints staging entry"),
        Err(e) if e.kind() == io::ErrorKind::NotFound => create_owner_dir(&staged)?,
        Err(e) => return Err(e.into()),
    }
    // Reject unsafe roots before use: staging must satisfy the
    // exclusive-ownership invariant before anything in it is removed —
    // the orphan cleanup below deletes owned names and must never run in a
    // namespace an untrusted writer could shape.
    crate::ownership::ensure_exclusive_dir(&staged).context("unsafe checkpoints staging")?;
    let same_device = fs::metadata(&staged)?.dev() == fs::metadata(root)?.dev();
    #[cfg(target_os = "linux")]
    let same_mount =
        same_device && crate::directory::mount_id(&staged)? == crate::directory::mount_id(root)?;
    #[cfg(not(target_os = "linux"))]
    let same_mount = same_device;
    ensure!(
        same_mount,
        "checkpoint staging is on a different mount; atomic rename unavailable"
    );
    for entry in fs::read_dir(&staged)? {
        let entry = entry?;
        let owned = entry.file_name().as_encoded_bytes().starts_with(b".stage-");
        if owned && entry.file_type()?.is_file() {
            let _ = fs::remove_file(entry.path());
        } else {
            diagnostic!(
                "leaving unexpected checkpoints staging entry {:?}",
                entry.file_name()
            );
        }
    }
    Ok(())
}

/// Create a directory owned exclusively by the trusted identity: mode
/// 0700 whatever the ambient umask grants, then sync the parent. Only the
/// checkpoint store's own new sidecar directories are created this way —
/// an existing directory (including any real vault directory) is never
/// chmod'ed or chown'ed; an unsafe pre-existing root is rejected instead.
fn create_owner_dir(path: &Path) -> anyhow::Result<()> {
    rustix::fs::mkdir(
        path,
        rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR | rustix::fs::Mode::XUSR,
    )
    .map_err(io::Error::from)
    .with_context(|| format!("cannot create {}", path.display()))?;
    if let Some(parent) = path.parent() {
        sync_dir(parent)?;
    }
    Ok(())
}

/// Move a damaged slot out of the way as evidence under a fixed name. The
/// rename moves the entry itself and never follows a symlink; failure leaves
/// the object in place and GET refuses the slot until a publisher re-publishes.
fn quarantine(path: &Path, detail: &str) {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let moved = path.with_file_name(format!("damaged-{stamp:x}"));
    match fs::rename(path, &moved) {
        Ok(()) => diagnostic!("checkpoint sidecar damage quarantined: {detail}"),
        Err(_) => diagnostic!(
            "checkpoint sidecar damage not quarantinable: {detail}; GET refuses the slot"
        ),
    }
}

/// A pinned no-follow directory descriptor plus the filesystem identity it
/// was pinned with. Publication and cleanup are anchored to this descriptor;
/// every reuse revalidates the live path against the pinned identity, so a
/// swapped, renamed or symlinked directory refuses instead of being silently
/// written.
struct DirPin {
    dir: File,
    identity: (u64, u64),
}

fn identity_of(meta: &rustix::fs::Stat) -> (u64, u64) {
    #[cfg(target_os = "macos")]
    let dev = i64::from(meta.st_dev) as u64;
    #[cfg(target_os = "linux")]
    let dev = meta.st_dev;
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let dev = meta.st_dev as u64;
    (dev, meta.st_ino)
}

impl DirPin {
    fn open(path: &Path) -> anyhow::Result<Self> {
        let fd = rustix::fs::open(
            path,
            rustix::fs::OFlags::RDONLY
                | rustix::fs::OFlags::DIRECTORY
                | rustix::fs::OFlags::NOFOLLOW,
            rustix::fs::Mode::empty(),
        )
        .map_err(io::Error::from)
        .with_context(|| format!("cannot pin checkpoint directory {}", path.display()))?;
        let dir = File::from(fd);
        let meta = rustix::fs::fstat(&dir).map_err(io::Error::from)?;
        ensure!(
            rustix::fs::FileType::from_raw_mode(meta.st_mode) == rustix::fs::FileType::Directory,
            "pinned checkpoint entry is not a directory"
        );
        crate::ownership::ensure_exclusive_fd(&dir)
            .with_context(|| format!("unsafe checkpoint pin: {}", path.display()))?;
        Ok(Self {
            dir,
            identity: identity_of(&meta),
        })
    }

    /// The exclusive-ownership invariant on the pinned directory itself:
    /// checked on the descriptor, so a replaced path cannot hide a degraded
    /// inode and a degraded inode cannot hide behind a replaced path, and
    /// covering the platform's ACL and mount semantics as well as the stat
    /// bits.
    fn ownership(&self) -> anyhow::Result<()> {
        crate::ownership::ensure_exclusive_fd(&self.dir)
    }

    /// The live path must still resolve, no-follow, to this exact pinned
    /// directory: a missing, swapped, symlinked or non-directory entry
    /// refuses before any byte is staged or published.
    fn validate(&self, path: &Path) -> anyhow::Result<()> {
        let fd = rustix::fs::open(
            path,
            rustix::fs::OFlags::RDONLY
                | rustix::fs::OFlags::DIRECTORY
                | rustix::fs::OFlags::NOFOLLOW,
            rustix::fs::Mode::empty(),
        )
        .map_err(io::Error::from)
        .with_context(|| format!("cannot re-validate checkpoint directory {}", path.display()))?;
        let file = File::from(fd);
        let meta = rustix::fs::fstat(&file).map_err(io::Error::from)?;
        ensure!(
            rustix::fs::FileType::from_raw_mode(meta.st_mode) == rustix::fs::FileType::Directory,
            "checkpoint directory is no longer a real directory"
        );
        ensure!(
            identity_of(&meta) == self.identity,
            "checkpoint directory changed identity after open"
        );
        crate::ownership::ensure_exclusive_fd(&file)
            .with_context(|| format!("unsafe checkpoint pin: {}", path.display()))
    }
}

/// Open a checkpoint object without following a final symlink and pin the
/// descriptor: the read is served from the opened file, not re-resolved by
/// path. A missing name is `None`; any non-regular file is refused.
fn open_checked(path: &Path) -> anyhow::Result<Option<File>> {
    let fd = rustix::fs::open(
        path,
        rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::NOFOLLOW,
        rustix::fs::Mode::empty(),
    );
    let file: File = match fd {
        Ok(fd) => fd.into(),
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        Err(e) => return Err(io::Error::from(e).into()),
    };
    let meta = rustix::fs::fstat(&file)?;
    ensure!(
        rustix::fs::FileType::from_raw_mode(meta.st_mode) == rustix::fs::FileType::RegularFile,
        "checkpoint object is not a regular file"
    );
    Ok(Some(file))
}

fn load(root: &Path) -> Result<Option<(Slot, Vec<u8>)>, CheckpointError> {
    load_file(&root.join("current")).map_err(CheckpointError::from)
}

fn sync_dir(dir: &Path) -> std::io::Result<()> {
    File::open(dir)?.sync_all()
}

type Header = (u64, [u8; 32], [u8; 32], [u8; 32], u64, [u8; 32]);

fn read_header(f: &mut File) -> anyhow::Result<Header> {
    let mut header = [0u8; HDR];
    f.read_exact(&mut header).context("checkpoint header")?;
    ensure!(&header[..8] == MAGIC, "checkpoint magic");
    let seq = u64::from_be_bytes(header[8..16].try_into().unwrap());
    let mut vault_etag = [0u8; 32];
    vault_etag.copy_from_slice(&header[16..48]);
    let mut prefix = [0u8; 32];
    prefix.copy_from_slice(&header[48..80]);
    let mut stored_etag = [0u8; 32];
    stored_etag.copy_from_slice(&header[80..112]);
    let body_len = u64::from_be_bytes(header[112..120].try_into().unwrap());
    let mut stored_tuple = [0u8; 32];
    stored_tuple.copy_from_slice(&header[120..152]);
    ensure!(
        (MIN..=MAX).contains(&body_len),
        "checkpoint body length out of range"
    );
    Ok((seq, vault_etag, prefix, stored_etag, body_len, stored_tuple))
}

/// Stream the whole open object with one bounded buffer, verifying both
/// digests against the header, without materializing the body. Reads the
/// pinned descriptor itself, so the verified bytes are exactly the inode a
/// publication step renames.
fn digest_descriptor(f: &mut File) -> anyhow::Result<Slot> {
    f.rewind().context("checkpoint rewind")?;
    let (seq, vault_etag, prefix, stored_etag, body_len, stored_tuple) = read_header(f)?;
    let mut etag = blake3::Hasher::new();
    let mut tuple = tuple_prefix(seq, &vault_etag, &prefix, &stored_etag, body_len);
    let mut buf = [0u8; 64 * 1024];
    let mut remaining = body_len;
    loop {
        let want = buf.len().min(usize::try_from(remaining).unwrap());
        f.read_exact(&mut buf[..want]).context("checkpoint body")?;
        etag.update(&buf[..want]);
        tuple.update(&buf[..want]);
        remaining -= want as u64;
        if remaining == 0 {
            break;
        }
    }
    ensure!(f.read(&mut [0u8; 1])? == 0, "checkpoint trailing bytes");
    ensure!(
        etag.finalize().as_bytes() == &stored_etag,
        "checkpoint ciphertext integrity mismatch"
    );
    ensure!(
        tuple.finalize().as_bytes() == &stored_tuple,
        "checkpoint tuple integrity mismatch"
    );
    Ok(Slot {
        bindings: Bindings {
            seq,
            vault_etag,
            prefix,
        },
        etag: stored_etag,
        body_len,
        tuple_digest: stored_tuple,
    })
}

/// Stream a checkpoint object by name with the no-follow open and digest
/// checks of the serving path. Test-only: staging reads back through the
/// pinned candidate descriptor itself (`digest_descriptor`).
#[cfg(test)]
fn digest_slot(path: &Path) -> anyhow::Result<Option<Slot>> {
    let mut f = match open_checked(path)? {
        Some(f) => f,
        None => return Ok(None),
    };
    digest_descriptor(&mut f).map(Some)
}

fn load_file(path: &Path) -> anyhow::Result<Option<(Slot, Vec<u8>)>> {
    let mut f = match open_checked(path)? {
        Some(f) => f,
        None => return Ok(None),
    };
    let (seq, vault_etag, prefix, stored_etag, body_len, stored_tuple) = read_header(&mut f)?;
    let mut body = vec![0u8; body_len as usize];
    f.read_exact(&mut body).context("checkpoint body")?;
    ensure!(f.read(&mut [0u8; 1])? == 0, "checkpoint trailing bytes");
    let computed_etag = *blake3::hash(&body).as_bytes();
    ensure!(
        computed_etag == stored_etag,
        "checkpoint ciphertext integrity mismatch"
    );
    let computed_tuple = tuple_digest(seq, &vault_etag, &prefix, &stored_etag, body_len, &body);
    ensure!(
        computed_tuple == stored_tuple,
        "checkpoint tuple integrity mismatch"
    );
    Ok(Some((
        Slot {
            bindings: Bindings {
                seq,
                vault_etag,
                prefix,
            },
            etag: stored_etag,
            body_len,
            tuple_digest: stored_tuple,
        },
        body,
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, CheckpointStore) {
        let dir = tempfile::tempdir().unwrap();
        let s = CheckpointStore::open(dir.path().join("checkpoints")).unwrap();
        (dir, s)
    }

    fn bindings(seq: u64) -> Bindings {
        Bindings {
            seq,
            vault_etag: [7u8; 32],
            prefix: [9u8; 32],
        }
    }

    /// A spooled body above the in-memory threshold, exercising the file
    /// descriptor path of `Source` end to end.
    fn file_spool(bytes: &[u8]) -> (tempfile::TempDir, Spool) {
        let dir = tempfile::tempdir().unwrap();
        let mut hash = blake3::Hasher::new();
        hash.update(bytes);
        // Open read+write like the receive-path temp files; a write-only
        // descriptor could not be streamed back.
        let mut f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(dir.path().join("spool"))
            .unwrap();
        f.write_all(bytes).unwrap();
        f.sync_all().unwrap();
        let receipt = crate::readback::Receipt {
            length: bytes.len() as u64,
            hash: hash.finalize(),
        };
        (dir, Spool::File(f, receipt))
    }

    fn staging_files(s: &CheckpointStore) -> Vec<std::path::PathBuf> {
        fs::read_dir(s.root.join(".staging"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect()
    }

    fn set_mode(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        let mut p = fs::metadata(path).unwrap().permissions();
        p.set_mode(mode);
        fs::set_permissions(path, p).unwrap();
    }

    fn mode_of(path: &Path) -> u32 {
        fs::symlink_metadata(path).unwrap().mode() & 0o777
    }

    #[test]
    fn staged_file_spool_round_trips_and_leaves_no_staging_entry() {
        let (d, s) = store();
        let bytes: Vec<u8> = (0..100_000u32).map(|i| (i * 7 % 251) as u8).collect();
        let (_spool_dir, spool) = file_spool(&bytes);
        let staged = s.stage(spool, None, bindings(3), [7u8; 32], 10).unwrap();
        let path = staged.path.clone();
        assert!(path.exists(), "staged file exists before commit");
        let etag = staged.slot.etag;
        match s.commit(None, bindings(3), [7u8; 32], 10, staged).unwrap() {
            PutOutcome::Created(slot) => assert_eq!(slot.etag, etag),
            _ => panic!("expected create"),
        }
        assert!(!path.exists(), "commit renames the staged file away");
        assert_eq!(staging_files(&s).len(), 0);
        let (slot, body) = s.get().unwrap().unwrap();
        assert_eq!(body, bytes);
        assert_eq!(slot.etag, *blake3::hash(&bytes).as_bytes());
        drop(d);
    }

    #[test]
    fn dropped_stage_removes_its_private_file_without_publishing() {
        let (d, s) = store();
        let (_spool_dir, spool) = file_spool(b"never committed");
        let staged = s.stage(spool, None, bindings(1), [7u8; 32], 10).unwrap();
        let path = staged.path.clone();
        drop(staged);
        assert!(!path.exists(), "a dropped stage removes its own file");
        assert!(s.get().unwrap().is_none());
        drop(d);
    }

    #[test]
    fn failed_commit_removes_the_staged_file_and_keeps_the_slot() {
        let (d, s) = store();
        s.put(None, bindings(5), [7u8; 32], 10, b"current".to_vec())
            .unwrap();
        let cur = s.get().unwrap().unwrap().0.etag;
        let (_spool_dir, spool) = file_spool(b"lost race");
        let staged = s
            .stage(spool, Some(cur), bindings(6), [7u8; 32], 10)
            .unwrap();
        let path = staged.path.clone();
        // A racing publisher moved the slot before this commit's turn.
        s.put(Some(cur), bindings(6), [7u8; 32], 10, b"winner".to_vec())
            .unwrap();
        let err = s
            .commit(Some(cur), bindings(7), [7u8; 32], 10, staged)
            .err()
            .unwrap();
        assert!(matches!(err, CheckpointError::Precondition(_)));
        assert!(!path.exists(), "a failed commit removes the staged file");
        assert_eq!(staging_files(&s).len(), 0);
        assert_eq!(s.get().unwrap().unwrap().1, b"winner");
        drop(d);
    }

    #[test]
    fn readback_digest_check_refuses_tampered_staged_bytes() {
        let (d, s) = store();
        let (_spool_dir, spool) = file_spool(&vec![3u8; 4096]);
        let staged = s.stage(spool, None, bindings(2), [7u8; 32], 10).unwrap();
        // Flip one body byte after the read-back, as damaged scratch
        // would look: the streaming digest check must refuse it.
        let mut bytes = fs::read(&staged.path).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0xff;
        fs::write(&staged.path, &bytes).unwrap();
        let err = digest_slot(&staged.path).err().unwrap().to_string();
        assert!(err.contains("ciphertext integrity"), "{err}");
        drop(staged);
        drop(d);
    }

    #[test]
    fn stage_refuses_out_of_range_bodies_before_touching_the_filesystem() {
        let (d, s) = store();
        for len in [0usize, (MAX as usize) + 1] {
            let err = s
                .stage(
                    Spool::Small(vec![0u8; len]),
                    None,
                    bindings(1),
                    [7u8; 32],
                    10,
                )
                .err()
                .unwrap();
            assert!(matches!(err, CheckpointError::OutOfRange(_)));
            // The staging directory is created at open, but no attempt may
            // have left a candidate file behind.
            assert_eq!(fs::read_dir(s.root.join(".staging")).unwrap().count(), 0);
        }
        drop(d);
    }

    #[test]
    fn spool_bytes_that_changed_after_receipt_are_refused_before_staging() {
        let (d, s) = store();
        let dir = tempfile::tempdir().unwrap();
        let mut f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(dir.path().join("spool"))
            .unwrap();
        f.write_all(b"staged candidate bytes").unwrap();
        f.rewind().unwrap();
        // A receipt recorded for different bytes: the receive path's hash
        // no longer matches the spool, so staging must refuse before any
        // candidate file exists.
        let receipt = crate::readback::Receipt {
            length: 3,
            hash: blake3::hash(b"abc"),
        };
        let err = s
            .stage(Spool::File(f, receipt), None, bindings(1), [7u8; 32], 10)
            .err()
            .unwrap();
        assert!(
            matches!(err, CheckpointError::Damage(ref e) if e.to_string().contains("spool changed")),
            "{err:?}"
        );
        assert_eq!(fs::read_dir(s.root.join(".staging")).unwrap().count(), 0);
        drop(d);
    }

    #[test]
    fn unwritable_staging_directory_fails_without_touching_the_slot() {
        if rustix::process::geteuid().is_root() {
            // Root can bypass mode-bit denial. This is not permission coverage:
            // the qualification runner must also execute this test as non-root.
            eprintln!("SKIP: mode 0555 denial requires non-root (euid=0)");
            return;
        }
        let (d, s) = store();
        s.put(None, bindings(5), [7u8; 32], 10, b"kept".to_vec())
            .unwrap();
        let (slot, body) = s.get().unwrap().unwrap();
        {
            let mut perms = fs::metadata(&s.root).unwrap().permissions();
            use std::os::unix::fs::PermissionsExt;
            perms.set_mode(0o555);
            fs::set_permissions(&s.root, perms).unwrap();
        }
        let err = s
            .put(
                Some(slot.etag),
                bindings(6),
                [7u8; 32],
                10,
                b"refused".to_vec(),
            )
            .err()
            .unwrap();
        assert!(matches!(err, CheckpointError::Damage(_)), "{err:?}");
        {
            let mut perms = fs::metadata(&s.root).unwrap().permissions();
            use std::os::unix::fs::PermissionsExt;
            perms.set_mode(0o755);
            fs::set_permissions(&s.root, perms).unwrap();
        }
        // The write boundary changed nothing: same slot, no leftovers.
        assert_eq!(s.get().unwrap().unwrap(), (slot, body));
        assert_eq!(staging_files(&s).len(), 0);
        drop(d);
    }

    #[test]
    fn open_cleans_owned_staging_orphans_and_keeps_foreign_entries() {
        let (d, s) = store();
        s.put(None, bindings(5), [7u8; 32], 10, b"kept".to_vec())
            .unwrap();
        let staging = s.root.join(".staging");
        fs::write(staging.join(".stage-0000000000000042"), b"orphan").unwrap();
        fs::write(staging.join("operator-notes"), b"keep me").unwrap();
        fs::create_dir(staging.join(".stage-subdir")).unwrap();
        fs::write(staging.join(".stage-subdir"), b"").unwrap_err(); // dir stays
        let link_target = d.path().join("outside");
        fs::write(&link_target, b"target").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&link_target, staging.join(".stage-link")).unwrap();
        let root = s.root.clone();
        drop(s);
        let s = CheckpointStore::open(root).unwrap();
        assert!(!staging.join(".stage-0000000000000042").exists());
        assert_eq!(
            fs::read(staging.join("operator-notes")).unwrap(),
            b"keep me"
        );
        assert!(staging.join(".stage-subdir").is_dir());
        #[cfg(unix)]
        assert!(staging.join(".stage-link").exists());
        // The symlink target was never touched.
        assert_eq!(fs::read(&link_target).unwrap(), b"target");
        let (slot, body) = s.get().unwrap().unwrap();
        assert_eq!(body, b"kept");
        assert_eq!(slot.bindings.seq, 5);
        drop(d);
    }

    #[test]
    fn open_refuses_symlinked_or_non_directory_staging() {
        let (d, s) = store();
        s.put(None, bindings(1), [7u8; 32], 10, b"body".to_vec())
            .unwrap();
        drop(s);
        let root = d.path().join("checkpoints");
        let staged = root.join(".staging");
        fs::remove_dir_all(&staged).unwrap();
        fs::write(&staged, b"a file, not a directory").unwrap();
        let err = CheckpointStore::open(root.clone())
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("staging"), "{err}");
        fs::remove_file(&staged).unwrap();
        let outside = d.path().join("elsewhere");
        fs::create_dir(&outside).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, &staged).unwrap();
        let err = CheckpointStore::open(root).err().unwrap().to_string();
        assert!(err.contains("staging"), "{err}");
        // The symlink target was never written into.
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
        drop(d);
    }

    #[test]
    fn open_refuses_a_symlinked_checkpoints_root() {
        let d = tempfile::tempdir().unwrap();
        let outside = d.path().join("outside");
        fs::create_dir(&outside).unwrap();
        let link = d.path().join("checkpoints");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        let err = CheckpointStore::open(link).err().unwrap().to_string();
        assert!(err.contains("invalid checkpoints"), "{err}");
        drop(d);
    }

    #[test]
    fn open_quarantines_a_corrupt_slot_and_serves_absent() {
        let (d, s) = store();
        s.put(None, bindings(5), [7u8; 32], 10, b"damaged body".to_vec())
            .unwrap();
        drop(s);
        let root = d.path().join("checkpoints");
        let mut bytes = fs::read(root.join("current")).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0xff;
        fs::write(root.join("current"), &bytes).unwrap();
        let s = CheckpointStore::open(root.clone()).unwrap();
        // The cache serves absent; the corrupt object is kept as evidence
        // under a damaged- name.
        assert!(s.get().unwrap().is_none());
        assert!(!root.join("current").exists());
        let evidence: Vec<_> = fs::read_dir(&root)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| {
                p.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("damaged-")
            })
            .collect();
        assert_eq!(evidence.len(), 1);
        assert_eq!(fs::read(&evidence[0]).unwrap(), bytes);
        // A publisher re-establishes the slot with a fresh create.
        match s
            .put(None, bindings(6), [7u8; 32], 10, b"again".to_vec())
            .unwrap()
        {
            PutOutcome::Created(_) => (),
            _ => panic!("expected create after quarantine"),
        }
        assert_eq!(s.get().unwrap().unwrap().1, b"again");
        drop(d);
    }

    #[test]
    fn open_never_follows_a_symlinked_current_slot() {
        let (d, s) = store();
        s.put(None, bindings(5), [7u8; 32], 10, b"real body".to_vec())
            .unwrap();
        drop(s);
        let root = d.path().join("checkpoints");
        // Point `current` at a decoy copy in another directory.
        let decoy_dir = tempfile::tempdir().unwrap();
        let decoy = decoy_dir.path().join("decoy");
        fs::copy(root.join("current"), &decoy).unwrap();
        fs::remove_file(root.join("current")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&decoy, root.join("current")).unwrap();
        let s = CheckpointStore::open(root.clone()).unwrap();
        assert!(s.get().unwrap().is_none(), "symlinked slot is refused");
        // The decoy itself was never read into the store nor moved.
        assert!(decoy.exists(), "decoy stays put");
        // The symlink entry (not its target) was quarantined.
        assert!(!root.join("current").exists());
        let evidence = fs::read_dir(&root)
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| {
                p.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("damaged-")
            })
            .unwrap();
        #[cfg(unix)]
        {
            let m = fs::symlink_metadata(&evidence).unwrap();
            assert!(m.file_type().is_symlink());
        }
        assert!(decoy.exists(), "quarantine moved the link, not the target");
        drop(d);
    }

    #[test]
    fn verify_reports_a_dangling_or_non_regular_current() {
        let (d, s) = store();
        s.put(None, bindings(5), [7u8; 32], 10, b"body".to_vec())
            .unwrap();
        drop(s);
        let root = d.path().join("checkpoints");
        let cur = root.join("current");
        assert!(verify_file(&cur).is_ok());
        fs::remove_file(&cur).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(root.join("nowhere"), &cur).unwrap();
        assert!(verify_file(&cur).is_err(), "dangling symlink refused");
        fs::remove_file(&cur).unwrap();
        fs::create_dir(&cur).unwrap();
        assert!(verify_file(&cur).is_err(), "directory refused");
        drop(d);
    }

    #[test]
    fn create_then_replace_is_monotonic_and_cas() {
        let (_d, s) = store();
        let body = b"opaque".to_vec();
        match s
            .put(None, bindings(5), [7u8; 32], 10, body.clone())
            .unwrap()
        {
            PutOutcome::Created(slot) => assert_eq!(slot.bindings.seq, 5),
            _ => panic!("expected create"),
        }
        // Non-monotonic seq rejected.
        assert!(matches!(
            s.put(
                Some(s.get().unwrap().unwrap().0.etag),
                bindings(4),
                [7u8; 32],
                10,
                body.clone()
            ),
            Err(CheckpointError::Precondition(_))
        ));
        // Wrong CAS token rejected.
        assert!(matches!(
            s.put(Some([1u8; 32]), bindings(6), [7u8; 32], 10, body.clone()),
            Err(CheckpointError::Precondition(_))
        ));
        // Wrong header ETag rejected.
        assert!(matches!(
            s.put(None, bindings(6), [8u8; 32], 10, body.clone()),
            Err(CheckpointError::Precondition(_))
        ));
        // Future seq rejected.
        assert!(matches!(
            s.put(None, bindings(11), [7u8; 32], 10, body.clone()),
            Err(CheckpointError::BadSeq(_))
        ));
        let cur = s.get().unwrap().unwrap().0;
        // Re-labelling same ciphertext rejected.
        assert!(matches!(
            s.put(Some(cur.etag), bindings(6), [7u8; 32], 10, body.clone()),
            Err(CheckpointError::Precondition(_))
        ));
        let body2 = b"newer".to_vec();
        match s
            .put(Some(cur.etag), bindings(6), [7u8; 32], 10, body2.clone())
            .unwrap()
        {
            PutOutcome::Replaced(slot) => assert_eq!(slot.bindings.seq, 6),
            _ => panic!("expected replace"),
        }
        let (slot, bytes) = s.get().unwrap().unwrap();
        assert_eq!(bytes, body2);
        assert_eq!(slot.etag, *blake3::hash(&body2).as_bytes());
    }

    #[test]
    fn get_is_absent_before_initialization() {
        let (_d, s) = store();
        assert!(s.get().unwrap().is_none());
    }

    #[test]
    fn corrupt_object_returns_damage_error() {
        let (d, s) = store();
        let body = b"opaque".to_vec();
        s.put(None, bindings(5), [7u8; 32], 10, body).unwrap();
        let path = d.path().join("checkpoints").join("current");
        let mut bytes = fs::read(&path).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0xff;
        fs::write(&path, &bytes).unwrap();
        assert!(matches!(s.get(), Err(CheckpointError::Damage(_))));
    }

    #[test]
    fn metadata_disk_flip_returns_damage_error() {
        // Header layout: magic(8) + seq(8) + vault_etag(32) + prefix(32) + ...
        for offset in [8usize, 16usize, 48usize] {
            let (d, s) = store();
            let body = b"opaque".to_vec();
            s.put(None, bindings(5), [7u8; 32], 10, body).unwrap();
            let path = d.path().join("checkpoints").join("current");
            let mut bytes = fs::read(&path).unwrap();
            bytes[offset] ^= 0xff;
            fs::write(&path, &bytes).unwrap();
            assert!(
                matches!(s.get(), Err(CheckpointError::Damage(_))),
                "metadata flip at offset {offset} must return Damage"
            );
        }
    }

    /// M03 regression: a candidate swapped in under the staged name after
    /// verification refuses the publication turn, never publishes foreign
    /// bytes, never deletes the swapped-in entry on cleanup, and leaves the
    /// previously published slot byte for byte intact.
    #[test]
    fn swapped_staged_candidate_refuses_publication_and_keeps_the_slot() {
        let (d, s) = store();
        s.put(None, bindings(5), [7u8; 32], 10, b"original".to_vec())
            .unwrap();
        let original = s.get().unwrap().unwrap();
        let (_spool_dir, spool) = file_spool(b"verified candidate");
        let staged = s
            .stage(spool, Some(original.0.etag), bindings(6), [7u8; 32], 10)
            .unwrap();
        let path = staged.path.clone();
        // Replace the verified name with foreign bytes before the turn.
        let foreign = d.path().join("foreign");
        fs::write(&foreign, b"foreign bytes").unwrap();
        fs::rename(&foreign, &path).unwrap();
        let err = s
            .commit(Some(original.0.etag), bindings(6), [7u8; 32], 10, staged)
            .err()
            .unwrap();
        assert!(
            matches!(err, CheckpointError::Damage(ref e) if e.to_string().contains("identity")),
            "{err:?}"
        );
        // The original slot is retained, unchanged and still served.
        assert_eq!(s.get().unwrap().unwrap(), original);
        // The swapped-in file was never published nor cleaned up as ours.
        assert_eq!(fs::read(&path).unwrap(), b"foreign bytes");
        drop(d);
    }

    /// M03 regression: a symlink planted under the staged name is refused
    /// without following it, keeping the original slot.
    #[cfg(unix)]
    #[test]
    fn symlinked_staged_name_refuses_without_following() {
        let (d, s) = store();
        s.put(None, bindings(5), [7u8; 32], 10, b"original".to_vec())
            .unwrap();
        let original = s.get().unwrap().unwrap();
        let (_spool_dir, spool) = file_spool(b"staged body");
        let staged = s
            .stage(spool, Some(original.0.etag), bindings(6), [7u8; 32], 10)
            .unwrap();
        let path = staged.path.clone();
        let decoy = d.path().join("decoy");
        fs::write(&decoy, b"decoy bytes").unwrap();
        fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&decoy, &path).unwrap();
        let err = s
            .commit(Some(original.0.etag), bindings(6), [7u8; 32], 10, staged)
            .err()
            .unwrap();
        assert!(matches!(err, CheckpointError::Damage(_)), "{err:?}");
        assert_eq!(s.get().unwrap().unwrap(), original);
        // The symlink was never followed or removed, and the decoy never
        // moved.
        assert!(path.symlink_metadata().unwrap().file_type().is_symlink());
        assert_eq!(fs::read(&decoy).unwrap(), b"decoy bytes");
        drop(d);
    }

    /// M03 regression: the staging directory replaced by a different real
    /// directory (indistinguishable from the pinned one to a path-only
    /// check) refuses every later stage, writes nothing into the foreign
    /// directory, and keeps the published slot.
    #[test]
    fn swapped_staging_directory_refuses_to_stage_and_keeps_the_slot() {
        let (d, s) = store();
        s.put(None, bindings(5), [7u8; 32], 10, b"original".to_vec())
            .unwrap();
        let original = s.get().unwrap().unwrap();
        let staging = s.root.join(".staging");
        fs::rename(&staging, d.path().join("staging-moved")).unwrap();
        fs::create_dir(&staging).unwrap();
        let (_spool_dir, spool) = file_spool(b"must not stage");
        let err = s
            .stage(spool, Some(original.0.etag), bindings(6), [7u8; 32], 10)
            .err()
            .unwrap();
        assert!(
            matches!(err, CheckpointError::Damage(ref e) if e.to_string().contains("identity")),
            "{err:?}"
        );
        // Nothing was written into the swapped-in directory.
        assert_eq!(fs::read_dir(&staging).unwrap().count(), 0);
        assert_eq!(s.get().unwrap().unwrap(), original);
        drop(d);
    }

    /// M03 regression: the whole sidecar root swapped after staging refuses
    /// the publication turn, so nothing is ever renamed into a namespace the
    /// server did not open; the original object survives with the pinned
    /// directory it was published into.
    #[test]
    fn swapped_sidecar_root_refuses_publication_and_keeps_the_original_object() {
        let (d, s) = store();
        s.put(None, bindings(5), [7u8; 32], 10, b"original".to_vec())
            .unwrap();
        let original = s.get().unwrap().unwrap();
        let (_spool_dir, spool) = file_spool(b"moved root");
        let staged = s
            .stage(spool, Some(original.0.etag), bindings(6), [7u8; 32], 10)
            .unwrap();
        let root = s.root.clone();
        let moved = d.path().join("sidecar-moved");
        fs::rename(&root, &moved).unwrap();
        fs::create_dir(&root).unwrap();
        let err = s
            .commit(Some(original.0.etag), bindings(6), [7u8; 32], 10, staged)
            .err()
            .unwrap();
        assert!(matches!(err, CheckpointError::Damage(_)), "{err:?}");
        // The original object stayed with the pinned (now renamed)
        // directory, byte for byte; the swapped-in root received nothing.
        let kept = fs::read(moved.join("current")).unwrap();
        assert_eq!(&kept[152..], b"original");
        assert!(!root.join("current").exists());
        // Cleanup removed exactly the candidate from the pinned staging
        // directory, leaving the published slot and nothing else.
        assert_eq!(fs::read_dir(moved.join(".staging")).unwrap().count(), 0);
        drop(d);
    }

    /// M03: the happy path still publishes through the pinned descriptors —
    /// stage via the pinned staging directory, read-back via the pinned
    /// candidate descriptor, publish via renameat, cleanup a no-op.
    #[test]
    fn pinned_publish_cycle_repeats_with_no_leftovers() {
        let (d, s) = store();
        for seq in 1..=3u64 {
            let expected = s.get().unwrap().map(|(slot, _)| slot.etag);
            let body = format!("cycle {seq}").into_bytes();
            let (_spool_dir, spool) = file_spool(&body);
            let staged = s
                .stage(spool, expected, bindings(seq), [7u8; 32], 10)
                .unwrap();
            let path = staged.path.clone();
            let outcome = s
                .commit(expected, bindings(seq), [7u8; 32], 10, staged)
                .unwrap();
            match (expected, outcome) {
                (None, PutOutcome::Created(_)) => (),
                (Some(_), PutOutcome::Replaced(_)) => (),
                _ => panic!("unexpected outcome for seq {seq}"),
            }
            assert!(!path.exists(), "publish renamed the candidate away");
            let (slot, served) = s.get().unwrap().unwrap();
            assert_eq!(served, body);
            assert_eq!(slot.bindings.seq, seq);
        }
        assert_eq!(staging_files(&s).len(), 0);
        drop(d);
    }

    // --- Exclusive namespace ownership: preconditions (M03) ---

    /// The sidecar directories the server creates are exclusively owned from
    /// the start: mode 0o700 exactly, whatever the ambient umask could have
    /// granted (a umask can only remove bits, never add them, so the
    /// explicit 0700 creation can never end up group- or other-writable).
    #[test]
    fn created_sidecar_directories_are_owner_only() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("checkpoints");
        CheckpointStore::open(root.clone()).unwrap();
        assert_eq!(mode_of(&root), 0o700);
        assert_eq!(mode_of(&root.join(".staging")), 0o700);
        drop(dir);
    }

    /// An existing group-writable checkpoints root is rejected at open
    /// before anything under it is created, cleaned, quarantined or
    /// written — and it is never chmod'ed to make it pass.
    #[test]
    fn open_refuses_a_group_writable_root_without_touching_anything_under_it() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("checkpoints");
        fs::create_dir(&root).unwrap();
        // A planted, corrupt-looking slot: if open ran any of its use steps,
        // this would be quarantined or served, and .staging would exist.
        fs::write(root.join("current"), b"planted junk").unwrap();
        set_mode(&root, 0o770);
        let err = CheckpointStore::open(root.clone())
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("unsafe"), "{err}");
        // Refused, not repaired: the mode is untouched, nothing was created
        // or removed under the root, and the planted slot was left alone.
        assert_eq!(mode_of(&root), 0o770, "never chmod'ed to pass");
        assert!(
            !root.join(".staging").exists(),
            "no use under an unsafe root"
        );
        assert_eq!(fs::read(root.join("current")).unwrap(), b"planted junk");
        // With exclusivity restored (by the operator, not the server), the
        // same root opens and the planted slot is handled as damage.
        set_mode(&root, 0o700);
        let s = CheckpointStore::open(root.clone()).unwrap();
        assert!(s.get().unwrap().is_none(), "planted slot is not served");
        let evidence: Vec<_> = fs::read_dir(&root)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .filter(|n| n.to_string_lossy().starts_with("damaged-"))
            .collect();
        assert_eq!(evidence.len(), 1, "planted slot quarantined once safe");
        drop(dir);
    }

    /// An unsafe staging directory refuses the whole open before the orphan
    /// cleanup runs, so no name is ever removed in a namespace the
    /// exclusive-ownership invariant does not cover.
    #[test]
    fn open_refuses_an_unsafe_staging_before_cleaning_orphans() {
        let (d, s) = store();
        s.put(None, bindings(5), [7u8; 32], 10, b"kept".to_vec())
            .unwrap();
        let staging = s.root.join(".staging");
        fs::write(staging.join(".stage-0000000000000042"), b"orphan").unwrap();
        drop(s);
        set_mode(&staging, 0o770);
        let root = d.path().join("checkpoints");
        let err = CheckpointStore::open(root.clone())
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("unsafe"), "{err}");
        // The orphan survived: cleanup never ran in the degraded namespace,
        // and the mode was left for the operator to fix.
        assert!(staging.join(".stage-0000000000000042").exists());
        assert_eq!(mode_of(&staging), 0o770, "never chmod'ed to pass");
        // With exclusivity restored, the same open succeeds and removes the
        // owned orphan.
        set_mode(&staging, 0o700);
        let s2 = CheckpointStore::open(root).unwrap();
        assert!(!staging.join(".stage-0000000000000042").exists());
        assert_eq!(s2.get().unwrap().unwrap().1, b"kept");
        drop(d);
    }

    // --- Final boundary (M03): changes landing inside the interval between
    // the last validation and the namespace syscall refuse as damage. ---

    /// The staged name is replaced by foreign bytes inside the final
    /// interval — after every pre-boundary validation has passed, before the
    /// rename syscall. The final-boundary gate refuses the publication: the
    /// slot is retained byte for byte and the foreign entry is never
    /// published, followed or removed.
    #[test]
    fn final_interval_name_swap_refuses_the_publish_rename_and_keeps_the_slot() {
        let (d, s) = store();
        s.put(None, bindings(5), [7u8; 32], 10, b"original".to_vec())
            .unwrap();
        let original = s.get().unwrap().unwrap();
        let (_spool_dir, spool) = file_spool(b"verified candidate");
        let staged = s
            .stage(spool, Some(original.0.etag), bindings(6), [7u8; 32], 10)
            .unwrap();
        let path = staged.path.clone();
        let foreign = d.path().join("foreign-final");
        fs::write(&foreign, b"foreign bytes").unwrap();
        let swap = path.clone();
        let _guard = install_boundary_hook(Box::new(move |stage| {
            if stage == "before_publish_rename" {
                fs::rename(&foreign, &swap).unwrap();
            }
        }));
        let err = s
            .commit(Some(original.0.etag), bindings(6), [7u8; 32], 10, staged)
            .err()
            .unwrap();
        drop(_guard);
        assert!(
            matches!(err, CheckpointError::Damage(ref e) if e.to_string().contains("final boundary")),
            "{err:?}"
        );
        assert_eq!(s.get().unwrap().unwrap(), original, "slot retained");
        assert_eq!(fs::read(&path).unwrap(), b"foreign bytes");
        drop(d);
    }

    /// The staging directory stops satisfying the exclusive-ownership
    /// invariant inside the final interval: the publication refuses before
    /// the rename, the slot is retained, and the refused candidate stays as
    /// evidence until the namespace is exclusive again.
    #[test]
    fn final_interval_staging_ownership_degradation_refuses_the_publish() {
        let (d, s) = store();
        s.put(None, bindings(5), [7u8; 32], 10, b"original".to_vec())
            .unwrap();
        let original = s.get().unwrap().unwrap();
        let staging = s.root.join(".staging");
        let (_spool_dir, spool) = file_spool(b"late candidate");
        let staged = s
            .stage(spool, Some(original.0.etag), bindings(6), [7u8; 32], 10)
            .unwrap();
        let path = staged.path.clone();
        let degrade = staging.clone();
        let _guard = install_boundary_hook(Box::new(move |stage| {
            if stage == "before_publish_rename" {
                set_mode(&degrade, 0o770);
            }
        }));
        let err = s
            .commit(Some(original.0.etag), bindings(6), [7u8; 32], 10, staged)
            .err()
            .unwrap();
        drop(_guard);
        assert!(
            matches!(err, CheckpointError::Damage(ref e) if e.to_string().contains("unsafe directory ownership")),
            "{err:?}"
        );
        assert_eq!(s.get().unwrap().unwrap(), original, "slot retained");
        assert!(path.exists(), "the refused candidate stays as evidence");
        assert_eq!(
            fs::read_dir(&staging).unwrap().count(),
            1,
            "nothing renamed"
        );
        // The operator restores exclusivity; the next startup removes the
        // owned orphan and the slot is still served.
        set_mode(&staging, 0o700);
        let root = s.root.clone();
        drop(s);
        let s2 = CheckpointStore::open(root.clone()).unwrap();
        assert_eq!(fs::read_dir(root.join(".staging")).unwrap().count(), 0);
        assert_eq!(s2.get().unwrap().unwrap(), original);
        drop(d);
    }

    /// The sidecar root itself stops satisfying the invariant inside the
    /// final interval: the publication refuses before the rename and the
    /// slot is retained; the candidate is cleaned from the (still safe)
    /// staging directory by the drop guard.
    #[test]
    fn final_interval_root_ownership_degradation_refuses_the_publish() {
        let (d, s) = store();
        s.put(None, bindings(5), [7u8; 32], 10, b"original".to_vec())
            .unwrap();
        let original = s.get().unwrap().unwrap();
        let root = s.root.clone();
        let (_spool_dir, spool) = file_spool(b"late candidate");
        let staged = s
            .stage(spool, Some(original.0.etag), bindings(6), [7u8; 32], 10)
            .unwrap();
        let degrade = root.clone();
        let _guard = install_boundary_hook(Box::new(move |stage| {
            if stage == "before_publish_rename" {
                set_mode(&degrade, 0o777);
            }
        }));
        let err = s
            .commit(Some(original.0.etag), bindings(6), [7u8; 32], 10, staged)
            .err()
            .unwrap();
        drop(_guard);
        assert!(
            matches!(err, CheckpointError::Damage(ref e) if e.to_string().contains("unsafe directory ownership")),
            "{err:?}"
        );
        assert_eq!(s.get().unwrap().unwrap(), original, "slot retained");
        assert_eq!(fs::read_dir(root.join(".staging")).unwrap().count(), 0);
        set_mode(&root, 0o700);
        drop(d);
    }

    /// A cancelled attempt whose cleanup boundary sees the staging
    /// directory degraded refuses to unlink: the candidate stays as
    /// evidence, nothing foreign is ever removed, and startup under the
    /// restored invariant removes the orphan.
    #[test]
    fn cleanup_boundary_degradation_refuses_the_unlink_and_keeps_the_candidate() {
        let (d, s) = store();
        let (_spool_dir, spool) = file_spool(b"cancelled");
        let staged = s.stage(spool, None, bindings(1), [7u8; 32], 10).unwrap();
        let path = staged.path.clone();
        let staging = s.root.join(".staging");
        let degrade = staging.clone();
        let _guard = install_boundary_hook(Box::new(move |stage| {
            if stage == "before_cleanup_unlink" {
                set_mode(&degrade, 0o770);
            }
        }));
        drop(staged); // the cancellation path
        drop(_guard);
        assert!(
            path.exists(),
            "refused cleanup keeps the candidate as evidence"
        );
        assert_eq!(
            mode_of(&staging),
            0o770,
            "the degrade landed, no unlink happened"
        );
        set_mode(&staging, 0o700);
        let root = s.root.clone();
        drop(s);
        CheckpointStore::open(root.clone()).unwrap();
        assert_eq!(fs::read_dir(root.join(".staging")).unwrap().count(), 0);
        drop(d);
    }

    // --- Combined narrow headroom and concurrent cancellation (M03) ---

    /// Narrow headroom above the hard floor admits exactly one checkpoint
    /// attempt peak; a concurrent attempt is refused before any staging;
    /// cancelling the in-flight attempt releases exactly its peak and
    /// removes exactly its own file through the final-boundary gate; the
    /// retry is then admitted and publishes.
    #[test]
    fn cancellation_under_narrow_headroom_releases_exactly_one_peak_for_the_retry() {
        let (d, s) = store();
        s.put(None, bindings(5), [7u8; 32], 10, b"original".to_vec())
            .unwrap();
        let original = s.get().unwrap().unwrap();

        let body = b"replacement body".to_vec();
        let peak = peak_allocation(body.len() as u64).unwrap();
        // Narrow headroom: exactly one attempt's peak above the hard floor.
        let free = crate::space::FLOOR + peak;
        let sample = || Ok(Some(free));
        let ledger = crate::space::Bodies::default();

        let r = ledger.admit(peak, sample).unwrap();
        // A concurrent attempt under the same narrow headroom is refused
        // before any staging: the floor leaves room for exactly one peak.
        assert_eq!(
            ledger.admit(peak, sample).err().unwrap().kind(),
            io::ErrorKind::StorageFull
        );

        // The in-flight attempt stages; the production wiring keeps the
        // reservation inside the staged candidate.
        let (_spool_dir, spool) = file_spool(&body);
        let mut staged = s
            .stage(spool, Some(original.0.etag), bindings(6), [7u8; 32], 10)
            .unwrap();
        staged.reservation = Some(r);
        let path = staged.path.clone();

        // Cancelled before its fenced turn: the drop guard removes exactly
        // its own file (through the final-boundary gate) and releases the
        // peak reservation.
        drop(staged);
        assert!(!path.exists(), "cancellation removes exactly its own file");
        assert_eq!(s.get().unwrap().unwrap(), original, "slot retained");

        // The retry is admitted against the released headroom — and a
        // concurrent third attempt is still refused.
        let r2 = ledger.admit(peak, sample).unwrap();
        assert_eq!(
            ledger.admit(peak, sample).err().unwrap().kind(),
            io::ErrorKind::StorageFull
        );
        let (_spool_dir, spool) = file_spool(&body);
        let mut staged = s
            .stage(spool, Some(original.0.etag), bindings(6), [7u8; 32], 10)
            .unwrap();
        staged.reservation = Some(r2);
        match s
            .commit(Some(original.0.etag), bindings(6), [7u8; 32], 10, staged)
            .unwrap()
        {
            PutOutcome::Replaced(slot) => assert_eq!(slot.bindings.seq, 6),
            _ => panic!("expected replace"),
        }
        assert_eq!(s.get().unwrap().unwrap().1, body);
        drop(d);
    }

    /// Even when the cancellation's cleanup unlink is refused at the final
    /// boundary, the dropped stage releases its reservation: the declared
    /// space bound holds whether or not the namespace mutation could run.
    #[test]
    fn refused_cleanup_still_releases_the_reservation_and_startup_cleans_the_evidence() {
        let (d, s) = store();
        let body = b"cancelled body".to_vec();
        let peak = peak_allocation(body.len() as u64).unwrap();
        let free = crate::space::FLOOR + peak;
        let sample = || Ok(Some(free));
        let ledger = crate::space::Bodies::default();
        let r = ledger.admit(peak, sample).unwrap();

        let (_spool_dir, spool) = file_spool(&body);
        let mut staged = s.stage(spool, None, bindings(1), [7u8; 32], 10).unwrap();
        staged.reservation = Some(r);
        let path = staged.path.clone();
        let staging = s.root.join(".staging");
        let degrade = staging.clone();
        let _guard = install_boundary_hook(Box::new(move |stage| {
            if stage == "before_cleanup_unlink" {
                set_mode(&degrade, 0o770);
            }
        }));
        drop(staged);
        drop(_guard);
        assert!(path.exists(), "the unlink was refused; the candidate stays");
        // The reservation was released with the dropped stage even though
        // the unlink was refused: the ledger admits exactly one fresh peak.
        let r2 = ledger.admit(peak, sample).unwrap();
        assert_eq!(
            ledger.admit(peak, sample).err().unwrap().kind(),
            io::ErrorKind::StorageFull
        );
        drop(r2);
        set_mode(&staging, 0o700);
        // Startup under the restored invariant removes the orphan.
        let root = s.root.clone();
        drop(s);
        CheckpointStore::open(root.clone()).unwrap();
        assert_eq!(fs::read_dir(root.join(".staging")).unwrap().count(), 0);
        drop(d);
    }
}
