//! Blocking, caller-driven sSync vault.
#![forbid(unsafe_code)]
mod types;
pub use types::*;
mod account;
pub mod folder_sync;
pub mod pairing;
pub mod qr;
pub use pairing::{ClaimedDeviceCredentials, DevicePairingQr, RegisteredDevice, parse_pairing_uri};
mod mutations;
mod transfer;
mod upload;
pub use transfer::{Fixed, TransferRunOptions, TransferSources, UploadBusyPolicy};
pub use upload::{
    ByteSource, CancelToken, TransferProgress, WriterOptions, thumbnail as upload_thumbnail,
};
mod blobdir;
mod blobs;
pub use blobs::FileReader;
mod browse;
pub use browse::{ChildCursor, Page, SearchCursor};
mod checkpoint;
pub use checkpoint::{
    CheckpointPublishError, GcCandidate, GcInspection, GcLivePreview, GcMismatchedRecord,
    GcPendingSnapshot, GcReport, GcSweepOutcome, GcSweepReport, PublishOutcome,
};
pub use ssync_net::{
    GcMode, GcStatus, GcSweepReceipt, StorageFeatures, has_embedded_private_mtls,
    private_mtls_default_url, private_mtls_hosts,
};
mod export;
mod export_queue;
pub use export_queue::{ExportJob, ExportKind};
mod index;
mod managed;
pub use managed::{
    ManagedConfirm, ManagedPending, ManagedPreview, ManagedReconciled, ManagedReconciliation,
    ManagedStageOutcome, ManagedSweepOutcome, ManagedSweepPending, ManagedValue, ManagedVault,
};
// Storage-extension wire types the app surface reads (§11 preview and the
// sweep confirmation's receipt).
pub use ssync_net::{
    ManagedReceiptEntry, ManagedSweepEntry, ManagedSweepManifest, ManagedSweepReceipt,
};
pub mod focus;
pub mod history;
pub use history::{TRASH_DIR_NAME, trash_bucket_id, trash_root_id};
mod pins;
pub mod policy;
pub use policy::{NetworkClass, PolicyBlock, TimeWindow, TransferPolicy};
pub mod preflight;
pub use preflight::{ConflictKind, NodeSource, UploadCandidate, UploadConflict};
mod query;
mod rank;
mod space;
mod uses;
mod work;
const APPLICATION_ID: u32 = 0x73537931;
#[cfg(test)]
mod tests;

use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use ssync_format::{LocalKey, MasterKey, RecoveryKey, VaultHeader};
use ssync_net::{HttpRemote, Remote, RemoteError, RemoteResult};
use std::{
    fs::{self, File},
    io::Read,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
};
use zeroize::Zeroizing;

#[derive(Clone)]
pub struct Vault {
    inner: Arc<Mutex<Shell>>,
    injected: Option<Arc<dyn Remote>>,
    /// Diagnostic: require prior-knowledge HTTP/2 (no HTTP/1 fallback) on this vault's own
    /// cleartext transport. Never persisted; TLS selection is unchanged.
    strict_h2c: bool,
    owner: u32,
    space: Arc<Mutex<space::Budget>>,
    blob_reads: Arc<blobs::BlobReads>,
    lane: Arc<Mutex<()>>,
    limits: Arc<transfer::Limits>,
    /// Session-scoped operator consent to trust the checkpoint publisher.
    /// Default off; reset on lock. Never persisted, never part of the header.
    trust: Arc<std::sync::atomic::AtomicBool>,
    /// Serializes private checkpoint bootstrap attempts within this process.
    bootstrap: Arc<Mutex<()>>,
    /// Serializes GC journal comparison and dispatch as one retry operation.
    gc_declaration: Arc<Mutex<()>>,
    /// Per-queue secondary diagnostic when an interrupted driver cannot reset `Running` rows.
    queue_cleanup: Arc<Mutex<[Option<QueueCleanupDiagnostic>; 2]>>,
}
const STORE: &str = "store.db";

/// Summary of an offline/local SQLCipher `store.db` compaction run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalCompactionReport {
    /// Total on-disk bytes of `store.db` (+ `-wal` / `-shm`) before compaction.
    pub bytes_before: u64,
    /// Total on-disk bytes of `store.db` (+ `-wal` / `-shm`) after compaction.
    pub bytes_after: u64,
    /// Physical disk bytes reclaimed (`bytes_before.saturating_sub(bytes_after)`).
    pub reclaimed_bytes: u64,
    /// Orphaned encrypted frame payloads (`seen.payload` + `version_frames`) pruned.
    pub pruned_frames: u64,
}
/// Per-connection settings. WAL mode is persistent and already set after creation.
const CONNECTION: &str = "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; PRAGMA journal_size_limit=16777216; PRAGMA synchronous=FULL; PRAGMA secure_delete=ON; PRAGMA cache_size=-65536;";
const HEADER: &str = "header";
const STORE_PART: &str = ".ssync-store-";
const SIDE_FILES: [&str; 3] = ["-wal", "-shm", "-journal"];
/// Files of builds that kept the index and import memory unencrypted. Never migrated or deleted.
const LEGACY: [&str; 2] = ["index.sqlite", "writer.sqlite"];

/// Settings given to `configure` on a vault that is not configured. Kept in memory only, until
/// the first successful unlock writes them into the encrypted store.
struct Pending {
    url: String,
    token: Zeroizing<String>,
    device: String,
    header: Vec<u8>,
}
/// Everything the vault knows while locked: paths and, when configured, the header bytes.
struct Shell {
    epoch: u64,
    data: PathBuf,
    blobs: PathBuf,
    /// `data_dir/header` when both it and `store.db` exist.
    configured: Option<Vec<u8>>,
    pending: Option<Pending>,
    session: Option<Inner>,
    /// Session token of the most recently installed session. Survives `lock`
    /// so a retired session can still report cleanup failures while no newer
    /// session owns the vault; replaced at the next unlock, cleared by
    /// `reset`. Holds only the zero-sized token, never key material.
    last_session: Option<Arc<()>>,
    closing: Option<Arc<work::WriterFence>>,
    draining: Option<Arc<query::Pool>>,
    // Dropped last, after the session's SQLCipher connection.
    locks: Vec<OwnedDirectory>,
}
struct SessionTransfers(CancelToken, Arc<ssync_net::TransportInterrupt>);
impl Drop for SessionTransfers {
    fn drop(&mut self) {
        self.1.interrupt();
        self.0.cancel();
    }
}
/// An unlocked session. Exists only while the store is open; dropping it closes the database
/// and erases the master key.
struct Inner {
    transfers: SessionTransfers,
    session_id: Arc<()>,
    readers: blobs::Readers,
    upload_keys: std::collections::HashMap<ssync_format::Id, ssync_format::FileKey>,
    // A blocked append in a retired session never holds up the next session.
    append_lane: Arc<Mutex<()>>,
    /// One transfer driver per session (CLIENT_API §7.1).
    transfer_lane: Arc<Mutex<()>>,
    /// One export driver per session (CLIENT_API §7.1).
    export_lane: Arc<Mutex<()>>,
    queries: Arc<query::Pool>,
    standby: Option<Disk>,
    disk: Disk,
    active: Option<work::Active>,
    credits: work::Effects,
    gc_recovery: Option<checkpoint::GcMismatchedConfirmation>,
    focus: focus::State,
    policy: policy::State,
    config: Option<(VaultHeader, Arc<dyn Remote>)>,
    master: Option<MasterKey>,
}
struct Disk {
    db: Connection,
    index_path: PathBuf,
    blobs: PathBuf,
    cache_fd: Arc<File>,
    clock: Arc<std::sync::atomic::AtomicI64>,
    uses: Arc<uses::Journal>,
    inventory: blobs::Inventory,
    watching_pins: bool,
    first_writer_job: bool,
}
impl std::ops::Deref for Inner {
    type Target = Disk;
    fn deref(&self) -> &Disk {
        &self.disk
    }
}
impl std::ops::DerefMut for Inner {
    fn deref_mut(&mut self) -> &mut Disk {
        &mut self.disk
    }
}
impl Inner {
    fn header(&self) -> Result<&VaultHeader> {
        Ok(&self.config.as_ref().ok_or(SsyncError::NotConfigured)?.0)
    }
    fn endpoint(&self) -> Result<Arc<dyn Remote>> {
        Ok(self
            .config
            .as_ref()
            .ok_or(SsyncError::NotConfigured)?
            .1
            .clone())
    }
    fn master(&self) -> Result<&MasterKey> {
        self.header()?;
        self.master.as_ref().ok_or(SsyncError::Locked)
    }
}
impl Disk {
    fn pin_revision(&self) -> Result<u64> {
        Ok(self
            .db
            .prepare_cached("SELECT pin_revision FROM config")?
            .query_row([], |r| r.get(0))?)
    }
    fn cursor(&self) -> Result<u64> {
        Ok(self
            .db
            .query_row("SELECT cursor FROM config", [], |r| r.get(0))?)
    }
}
/// A held vault mutex that is known to contain an unlocked session.
struct Unlocked<'a>(MutexGuard<'a, Shell>);
impl std::ops::Deref for Unlocked<'_> {
    type Target = Inner;
    fn deref(&self) -> &Inner {
        self.0
            .session
            .as_ref()
            .expect("Vault::unlocked checked the session")
    }
}
impl std::ops::DerefMut for Unlocked<'_> {
    fn deref_mut(&mut self) -> &mut Inner {
        self.0
            .session
            .as_mut()
            .expect("Vault::unlocked checked the session")
    }
}

#[derive(Clone)]
enum RequestScope {
    FixedReader,
    Session,
    PinWork(u64),
    CurrentFile {
        revision: u64,
        id: ssync_format::Id,
        seq: u64,
        op: usize,
    },
}
#[derive(Clone)]
struct Request {
    scope: RequestScope,
    epoch: u64,
    session: Arc<()>,
    remote: Arc<dyn Remote>,
    /// Ciphertext bytes this request fetched, authenticated and published locally.
    stored: Arc<std::sync::atomic::AtomicU64>,
}
impl Request {
    fn stored(&self, bytes: usize) {
        self.stored
            .fetch_add(bytes as u64, std::sync::atomic::Ordering::Relaxed);
    }
}
impl Unlocked<'_> {
    fn check_scope(&self, scope: &RequestScope) -> Result<()> {
        match *scope {
            RequestScope::PinWork(rev) if rev != self.pin_revision()? => {
                return Err(SsyncError::Cancelled);
            }
            RequestScope::CurrentFile {
                revision,
                id,
                seq,
                op,
            } if revision != self.cursor()? => {
                let current: bool = self.db.prepare_cached("SELECT EXISTS(SELECT 1 FROM nodes WHERE id=? AND visible=1 AND src=? AND op=?)")?.query_row(params![id, seq, op], |r| r.get(0))?;
                if !current {
                    return Err(SsyncError::Cancelled);
                }
            }
            _ => (),
        }
        Ok(())
    }
    fn request(&self) -> Result<Request> {
        Ok(Request {
            scope: RequestScope::Session,
            epoch: self.0.epoch,
            session: self.session_id.clone(),
            remote: self.endpoint()?,
            stored: Arc::default(),
        })
    }
}

fn side_path(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}
fn leaf(path: &Path) -> std::io::Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_symlink() => Err(std::io::Error::other("symbolic link in vault directory")),
        Ok(m) => Ok(Some(m)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}
fn check_store_names(path: &Path) -> Result<()> {
    leaf(path)?;
    for suffix in SIDE_FILES {
        leaf(&side_path(path, suffix))?;
    }
    Ok(())
}
fn remove_file(path: &Path) -> Result<()> {
    leaf(path)?;
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}
fn remove_store(data: &Path) -> Result<()> {
    let store = data.join(STORE);
    // Forget handoffs from a replaced or unreadable store too. Only the
    // reserved top-level names, never the sharded cache tree.
    for entry in fs::read_dir(data)? {
        let entry = entry?;
        if entry
            .file_name()
            .to_string_lossy()
            .starts_with(uses::PREFIX)
        {
            remove_file(&entry.path())?;
        }
    }
    // Side files first: a main file without them is still a consistent database.
    for suffix in SIDE_FILES {
        remove_file(&side_path(&store, suffix))?;
    }
    remove_file(&store)?;
    // The declaration journal is keyed to this store's identity: it must not
    // outlive it, or a fresh vault here fails closed on an unopenable file.
    checkpoint::remove_gc_journal(data)?;
    sync_dir(data)
}
fn sync_dir(path: &Path) -> Result<()> {
    #[cfg(test)]
    tests::maybe_fail_sync_dir(path)?;
    #[cfg(unix)]
    File::open(path)?.sync_all()?;
    // Windows can't flush a directory handle; NTFS journals the metadata.
    #[cfg(windows)]
    ssync_win32::open_dir_nofollow(path)?;
    Ok(())
}
fn write_header(data: &Path, bytes: &[u8]) -> Result<()> {
    publish_header(data, bytes, false)
}
fn publish_header(data: &Path, bytes: &[u8], first: bool) -> Result<()> {
    let mut part = tempfile::Builder::new()
        .prefix(".ssync-header-")
        .tempfile_in(data)?;
    std::io::Write::write_all(&mut part, bytes)?;
    part.as_file().sync_all()?;
    #[cfg(test)]
    {
        tests::before_header_rename(data);
        tests::first_unlock_cut("header-staged");
    }
    leaf(&data.join(HEADER))?;
    if first {
        part.persist_noclobber(data.join(HEADER))
            .map_err(|e| e.error)?;
    } else {
        part.persist(data.join(HEADER)).map_err(|e| e.error)?;
    }
    #[cfg(test)]
    tests::first_unlock_cut("header-renamed");
    sync_dir(data)
}
fn regular_file_exists(data: &Path, name: &str) -> Result<bool> {
    match leaf(&data.join(name))? {
        Some(m) if m.is_file() => Ok(true),
        Some(_) => Err(SsyncError::Corrupt(format!("{name} is not a regular file"))),
        None => Ok(false),
    }
}
fn read_header(data: &Path) -> Result<Option<Vec<u8>>> {
    if !regular_file_exists(data, HEADER)? {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    #[cfg(windows)]
    let file = ssync_win32::open_file_nofollow_ro(&data.join(HEADER))?;
    #[cfg(unix)]
    let file = File::from(rustix::fs::open(
        data.join(HEADER),
        rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::CLOEXEC | rustix::fs::OFlags::NOFOLLOW,
        rustix::fs::Mode::empty(),
    )?);
    file.take(4097).read_to_end(&mut bytes)?;
    if bytes.len() > 4096 {
        return Err(index::corrupt("oversize vault header"));
    }
    Ok(Some(bytes))
}
fn store_exists(data: &Path) -> Result<bool> {
    check_store_names(&data.join(STORE))?;
    regular_file_exists(data, STORE)
}

/// Opens a SQLCipher 4 store with 16 KiB cipher pages, keyed with the raw 32-byte
/// `key` (no password stretching). `Ok(None)`: the file does not authenticate with this key.
/// Temporary storage stays in memory, so statement journals and sorts never reach disk.
pub fn open_encrypted(path: &Path, key: &LocalKey, flags: OpenFlags) -> Result<Option<Connection>> {
    keyed_connection(path, key, flags, ConnectionUse::Standalone)
}

enum ConnectionUse {
    Standalone,
    Session,
    KeyProbe,
}

fn keyed_connection(
    path: &Path,
    key: &LocalKey,
    flags: OpenFlags,
    usage: ConnectionUse,
) -> Result<Option<Connection>> {
    check_store_names(path)?;
    let db = Connection::open_with_flags(path, flags | OpenFlags::SQLITE_OPEN_NOFOLLOW)?;
    if matches!(usage, ConnectionUse::KeyProbe) {
        // Authenticate against the real store, WAL included, but use SQLite's
        // private heap WAL index: a refused key must not even rewrite -shm.
        db.execute_batch("PRAGMA locking_mode=EXCLUSIVE")?;
    }
    if !matches!(usage, ConnectionUse::Standalone) {
        db.set_db_config(
            rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
            true,
        )?;
    }
    let cipher: Option<String> = db
        .query_row("PRAGMA cipher_version", [], |r| r.get(0))
        .optional()?;
    if cipher.is_none() {
        // A plain SQLite build ignores PRAGMA key and would write everything in the clear.
        return Err(SsyncError::Io("SQLite was built without encryption".into()));
    }
    let hex = Zeroizing::new(hex::encode(key.as_bytes()));
    let sql = Zeroizing::new(format!("PRAGMA key = \"x'{}'\";", hex.as_str()));
    db.execute_batch(&sql)?;
    db.execute_batch("PRAGMA cipher_page_size=16384; PRAGMA temp_store=MEMORY;")?;
    match db.query_row("SELECT count(*) FROM sqlite_schema", [], |r| {
        r.get::<_, i64>(0)
    }) {
        Ok(_) => Ok(Some(db)),
        Err(e) if e.sqlite_error_code() == Some(rusqlite::ErrorCode::NotADatabase) => Ok(None),
        Err(e) => Err(e.into()),
    }
}
/// Read-only access to an unlocked vault's store for tools such as the command line verifier.
/// `data_dir` is the directory given to `Vault::open`; `key` is `MasterKey::local_key()`.
pub fn open_store_read_only(data_dir: &Path, key: &LocalKey) -> Result<Connection> {
    // Match Vault::open's directory resolution (e.g. /var -> /private/var on macOS).
    // Never follow a symlink at the final store.db component.
    open_store(
        &fs::canonicalize(data_dir)?.join(STORE),
        key,
        OpenFlags::SQLITE_OPEN_READ_ONLY,
        false,
    )
}

fn open_store(
    path: &Path,
    key: &LocalKey,
    flags: OpenFlags,
    from_wrap: bool,
) -> Result<Connection> {
    check_store_names(path)?;
    let meta = fs::symlink_metadata(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            index::corrupt("missing store.db")
        } else {
            e.into()
        }
    })?;
    if !meta.is_file() || meta.len() == 0 || !meta.len().is_multiple_of(16384) {
        return Err(index::corrupt("incomplete store.db"));
    }
    let db = keyed_connection(
        path,
        key,
        flags | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        ConnectionUse::Session,
    )?
    .ok_or_else(|| {
        if from_wrap {
            index::corrupt("store.db failed authentication")
        } else {
            SsyncError::WrongPassword
        }
    })?;
    let version: i64 = db.pragma_query_value(None, "user_version", |r| r.get(0))?;
    let app: u32 = db.pragma_query_value(None, "application_id", |r| r.get(0))?;
    // Application id/version alone survive DROP TABLE. Do not execute schema DDL on open.
    let complete: bool = db.query_row(
        "SELECT count(*)=20 FROM sqlite_schema WHERE type='table' AND name IN (
        'config','seen','counters','nodes','chunks','pins','local','verified','verified_thumbs',
        'names','names_data','names_idx','names_docsize','names_config','totals','queued','pin_member','pin_rank','dirty_rank','missing_tail')",
        [],
        |r| r.get(0),
    )?;
    if app != APPLICATION_ID
        || version != 5
        || !complete
        || !db.query_row(
            "SELECT EXISTS(SELECT 1 FROM config WHERE singleton=1)",
            [],
            |r| r.get::<_, bool>(0),
        )?
    {
        return Err(index::corrupt("incomplete or unsupported sSync store"));
    }
    migrate_additive(&db)?;
    Ok(db)
}

/// Idempotent additive upgrades for pre-existing stores (see schema.sql).
/// Only CREATE TABLE IF NOT EXISTS and column-presence-checked ALTER TABLE,
/// so a legacy store.db opens with zero data loss.
fn migrate_additive(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS sync_folders(id TEXT PRIMARY KEY, local_path TEXT NOT NULL, remote_path TEXT NOT NULL,
            two_way INTEGER NOT NULL DEFAULT 1, interval_secs INTEGER NOT NULL DEFAULT 10, enabled INTEGER NOT NULL DEFAULT 1,
            last_sync_at_ms INTEGER, last_status TEXT, last_error TEXT);",
    )?;
    let has_column: bool = db
        .prepare("PRAGMA table_info(config)")?
        .query_map([], |r| r.get::<_, String>(1))?
        .collect::<rusqlite::Result<Vec<_>>>()?
        .iter()
        .any(|c| c == "last_sync_at_ms");
    if !has_column {
        db.execute("ALTER TABLE config ADD COLUMN last_sync_at_ms INTEGER", [])?;
    }
    Ok(())
}

impl Shell {
    fn check_directories(&self) -> Result<()> {
        for lock in &self.locks {
            lock.check()?;
        }
        Ok(())
    }
    fn retire_queries(&mut self) -> Option<Arc<query::Pool>> {
        if let Some(s) = &self.session {
            s.queries.cancel();
            self.draining = Some(s.queries.clone());
        }
        self.draining.clone()
    }
    fn cache_fd(&self) -> Result<Arc<File>> {
        Ok(Arc::new(
            self.locks
                .last()
                .expect("at least the data lease")
                .dir
                .try_clone()?,
        ))
    }
    fn state(&self) -> VaultState {
        if self.session.is_some() {
            VaultState::Unlocked
        } else if self.configured.is_some() || self.pending.is_some() {
            VaultState::Locked
        } else {
            VaultState::NotConfigured
        }
    }
    fn reload_locked_header(&mut self) -> Result<()> {
        if self.configured.is_some() && self.session.is_none() {
            self.configured = Some(
                read_header(&self.data)?
                    .ok_or_else(|| SsyncError::Corrupt("missing vault header".into()))?,
            );
        }
        Ok(())
    }
    fn header_bytes(&self) -> Result<&[u8]> {
        if let Some(bytes) = &self.configured {
            return Ok(bytes);
        }
        Ok(&self
            .pending
            .as_ref()
            .ok_or(SsyncError::NotConfigured)?
            .header)
    }
    fn unlock(
        &mut self,
        injected: &Option<Arc<dyn Remote>>,
        key: MasterKey,
        from_wrap: bool,
        strict_h2c: bool,
    ) -> Result<()> {
        if let Some(session) = &self.session {
            // Already open: the store proved this vault's key. Accept only that same key.
            return match session.master()?.as_bytes() == key.as_bytes() {
                true => Ok(()),
                false if from_wrap => Err(SsyncError::Corrupt("vault key changed".into())),
                false => Err(SsyncError::WrongPassword),
            };
        }
        let header = VaultHeader::from_json(self.header_bytes()?)?;
        let local = key.local_key();
        let path = self.data.join(STORE);
        if self.configured.is_none() {
            // A session key cannot be checked against the header, so it never creates a store.
            if !from_wrap {
                return Err(SsyncError::WrongPassword);
            }
            if let Some(p) = &self.pending {
                endpoint(injected, p.url.clone(), &p.token, strict_h2c)?;
            }
            header.verify_with_master_key(&key, header.vault_id())?;
            let canonical = header.to_json()?;
            self.create_store(&local)?;
            // store.db first, then header: a crash in between leaves the vault not configured.
            #[cfg(test)]
            if tests::FAIL_BEFORE_HEADER
                .lock()
                .is_ok_and(|mut d| d.take_if(|d| *d == self.data).is_some())
            {
                return Err(SsyncError::Io("injected failure before header".into()));
            }
            publish_header(&self.data, &canonical, true)?;
            self.configured = Some(canonical);
            self.pending = None;
        }
        if !from_wrap
            && let Err(header_error) = header.verify_with_master_key(&key, header.vault_id())
        {
            // A mismatching check can mean either a wrong key or a damaged
            // header. Only SQLCipher can distinguish those two cases.
            return match keyed_connection(
                &path,
                &local,
                OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
                ConnectionUse::KeyProbe,
            )? {
                None => Err(SsyncError::WrongPassword),
                Some(_) => Err(header_error.into()),
            };
        }
        let db = open_store(&path, &local, OpenFlags::SQLITE_OPEN_READ_WRITE, from_wrap)?;
        db.execute_batch(CONNECTION)?;
        db.set_prepared_statement_cache_capacity(96);
        let (url, token, device): (String, Zeroizing<String>, String) =
            db.query_row("SELECT url,token,device FROM config", [], |r| {
                Ok((r.get(0)?, Zeroizing::new(r.get(1)?), r.get(2)?))
            })?;
        header.verify_with_master_key(&key, header.vault_id())?;
        db.execute_batch(blobs::SCHEMA)?;
        db.execute_batch(upload::writer::SCHEMA)?;
        db.execute_batch(history::SCHEMA)?;
        history::repair_missing_version_blobs(&db, &(key.log_key(), *header.vault_id()))?;
        let ro = open_store(&path, &local, OpenFlags::SQLITE_OPEN_READ_ONLY, from_wrap)?;
        let cache_fd = self.cache_fd()?;
        let (uses, staged) = uses::Journal::open(&path, local)?;
        let last: i64 =
            db.query_row("SELECT coalesce(max(used),0) FROM local", [], |r| r.get(0))?;
        let clock = Arc::new(std::sync::atomic::AtomicI64::new(last.max(staged)));
        let disk = |db| Disk {
            uses: uses.clone(),
            clock: clock.clone(),
            cache_fd: cache_fd.clone(),
            db,
            index_path: path.clone(),
            blobs: self.blobs.clone(),
            inventory: Default::default(),
            watching_pins: false,
            first_writer_job: true,
        };
        let stop = Arc::new(ssync_net::TransportInterrupt::new());
        let remote: Arc<dyn Remote> = match injected {
            Some(remote) => remote.clone(),
            None => {
                let mut http = strict_http_remote(&url, &token, strict_h2c)?
                    .0
                    .with_interrupt(stop.clone());
                let sanitized: String = device
                    .chars()
                    .map(|c| {
                        if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                            c
                        } else {
                            '-'
                        }
                    })
                    .take(64)
                    .collect();
                let sanitized = sanitized.trim_matches('-');
                if !sanitized.is_empty()
                    && let Ok(tagged) = http.clone().with_device(sanitized)
                {
                    http = tagged;
                }
                Arc::new(http)
            }
        };
        let inner = Inner {
            session_id: Arc::new(()),
            transfers: SessionTransfers(CancelToken::new(), stop),
            readers: blobs::Readers::default(),
            upload_keys: Default::default(),
            append_lane: Default::default(),
            transfer_lane: Default::default(),
            export_lane: Default::default(),
            queries: query::Pool::with_reader(open_store(
                &path,
                &key.local_key(),
                OpenFlags::SQLITE_OPEN_READ_ONLY,
                from_wrap,
            )?)?,
            disk: disk(db),
            standby: Some(disk(ro)),
            active: None,
            credits: Default::default(),
            gc_recovery: None,
            focus: Default::default(),
            policy: Default::default(),
            config: Some((header, remote)),
            master: Some(key),
        };
        self.epoch += 1;
        self.draining = None;
        self.closing = None;
        // Published atomically with ownership: this is the install point.
        self.last_session = Some(inner.session_id.clone());
        self.session = Some(inner);
        Ok(())
    }
    fn create_store(&self, local: &LocalKey) -> Result<()> {
        let p = self.pending.as_ref().ok_or(SsyncError::NotConfigured)?;
        if store_exists(&self.data)? || regular_file_exists(&self.data, HEADER)? {
            return Err(index::corrupt("incomplete first unlock; configure again"));
        }
        let part = tempfile::Builder::new()
            .prefix(STORE_PART)
            .tempfile_in(&self.data)?;
        #[cfg(test)]
        tests::first_unlock_cut("temp");
        let db = open_encrypted(part.path(), local, OpenFlags::SQLITE_OPEN_READ_WRITE)?
            .ok_or_else(|| index::corrupt("new store.db failed authentication"))?;
        // Keep the private database self-contained for publication. WAL starts only on
        // the final name, never rename an open connection away from its side files.
        db.execute_batch("PRAGMA journal_mode=DELETE; PRAGMA synchronous=FULL;")?;
        db.execute_batch(include_str!("schema.sql"))?;
        db.execute_batch(include_str!("name_triggers.sql"))?;
        db.execute_batch(include_str!("accounting.sql"))?;
        db.execute_batch(include_str!("pin_summary.sql"))?;
        #[cfg(test)]
        tests::first_unlock_cut("schema");
        db.execute(
            "INSERT INTO config(singleton,url,token,device) VALUES(1,?,?,?)",
            params![p.url, p.token.as_str(), p.device],
        )?;
        #[cfg(test)]
        tests::first_unlock_cut("settings");
        db.close().map_err(|(_, e)| e)?;
        part.as_file().sync_all()?;
        #[cfg(test)]
        tests::first_unlock_cut("complete");
        part.persist_noclobber(self.data.join(STORE))
            .map_err(|e| e.error)?;
        #[cfg(test)]
        tests::first_unlock_cut("renamed");
        sync_dir(&self.data)?;
        #[cfg(test)]
        tests::first_unlock_cut("published");
        Ok(())
    }
}
fn directory(dir: String) -> Result<PathBuf> {
    if dir.is_empty() {
        return Err(SsyncError::InvalidArgument("empty directory".into()));
    }
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(&dir)?;
    #[cfg(windows)]
    ssync_win32::lock_private_dacl(Path::new(&dir))?;
    Ok(fs::canonicalize(dir)?)
}
struct DirectoryLock(File, u32);
impl Drop for DirectoryLock {
    fn drop(&mut self) {
        // Don't wait for a transient fork/exec copy of this description to close.
        if self.1 == std::process::id() {
            let _ = self.0.unlock();
        }
    }
}
fn own(dir: &Path) -> Result<DirectoryLock> {
    #[cfg(windows)]
    let file = ssync_win32::open_lock_file_nofollow(&dir.join(".ssync-vault.lock"))?;
    #[cfg(unix)]
    use rustix::fs::{Mode, OFlags, open};
    #[cfg(unix)]
    let file = File::from(open(
        dir.join(".ssync-vault.lock"),
        OFlags::RDWR | OFlags::CLOEXEC | OFlags::CREATE | OFlags::NOFOLLOW,
        Mode::RUSR | Mode::WUSR,
    )?);
    file.try_lock()
        .map_err(|e| SsyncError::Io(format!("cannot acquire vault directory: {e}")))?;
    Ok(DirectoryLock(file, std::process::id()))
}
struct OwnedDirectory {
    #[cfg(any(unix, windows))]
    path: PathBuf,
    #[cfg(any(unix, windows))]
    dir: File,
    #[cfg(unix)]
    _cache_lock: Option<DirectoryLock>,
    lease: DirectoryLock,
}
impl OwnedDirectory {
    fn open(path: &Path, purgeable_cache: bool) -> Result<Self> {
        // The CLI writer leases its durable state directory separately. Only
        // a distinct, purgeable cache root needs a second flock on the directory.
        #[cfg(unix)]
        let dir = File::open(path)?;
        #[cfg(windows)]
        let dir = ssync_win32::open_dir_nofollow(path)?;
        // ponytail: Windows can't LockFileEx a directory handle; the lease file
        // lock below is the only exclusion there. Add a cache lock file if needed.
        #[cfg(not(unix))]
        let _ = purgeable_cache;
        #[cfg(unix)]
        let cache_lock = if purgeable_cache {
            let f = dir.try_clone()?;
            f.try_lock()
                .map_err(|e| SsyncError::Io(format!("cannot acquire directory: {e}")))?;
            Some(DirectoryLock(f, std::process::id()))
        } else {
            None
        };
        Ok(Self {
            #[cfg(any(unix, windows))]
            path: path.into(),
            #[cfg(any(unix, windows))]
            dir,
            #[cfg(unix)]
            _cache_lock: cache_lock,
            lease: own(path)?,
        })
    }
    fn check(&self) -> Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            for (held, path) in [
                (&self.dir, self.path.clone()),
                (&self.lease.0, self.path.join(".ssync-vault.lock")),
            ] {
                let a = held.metadata()?;
                let b = fs::symlink_metadata(path)?;
                if (a.dev(), a.ino()) != (b.dev(), b.ino()) {
                    return Err(SsyncError::Io("vault directory lease changed".into()));
                }
            }
        }
        #[cfg(windows)]
        for (held, now) in [
            (&self.dir, ssync_win32::open_dir_nofollow(&self.path)?),
            (
                &self.lease.0,
                ssync_win32::open_file_nofollow_ro(&self.path.join(".ssync-vault.lock"))?,
            ),
        ] {
            let (a, b) = (ssync_win32::file_info(held)?, ssync_win32::file_info(&now)?);
            if (a.dev, a.ino) != (b.dev, b.ino) {
                return Err(SsyncError::Io("vault directory lease changed".into()));
            }
        }
        Ok(())
    }
}
fn endpoint(
    injected: &Option<Arc<dyn Remote>>,
    url: String,
    token: &str,
    strict_h2c: bool,
) -> Result<(Arc<dyn Remote>, String)> {
    if let Some(remote) = injected {
        return Ok((remote.clone(), url));
    }
    let (remote, url) = strict_http_remote(&url, token, strict_h2c)?;
    Ok((Arc::new(remote), url))
}

/// The single construction site for non-injected vault transports, so strict h2c
/// selection stays observable on the concrete `HttpRemote` from tests.
fn strict_http_remote(url: &str, token: &str, strict_h2c: bool) -> Result<(HttpRemote, String)> {
    let remote = HttpRemote::new(url, token)?;
    let url = remote.normalized_url();
    if strict_h2c && !url.starts_with("http://") {
        return Err(SsyncError::InvalidArgument(
            "--strict-h2c requires a configured http:// origin".into(),
        ));
    }
    Ok((remote.with_h2c(strict_h2c), url))
}
impl Vault {
    pub fn open(data_dir: String, cache_dir: String) -> Result<Self> {
        Self::open_inner(data_dir, cache_dir, None)
    }
    pub fn open_with_remote(
        data_dir: String,
        cache_dir: String,
        remote: Box<dyn Remote>,
    ) -> Result<Self> {
        Self::open_inner(data_dir, cache_dir, Some(Arc::from(remote)))
    }
    /// Diagnostic, off by default: require prior-knowledge HTTP/2 (no HTTP/1 fallback)
    /// for this vault's own transport, on cleartext `http://` origins only.
    ///
    /// Must be called before unlocking (or `create`/`join`), because `Shell::unlock`
    /// returns early when a session is already open and fixes the transport in the
    /// session config at unlock time. Has no effect on injected remotes.
    pub fn set_strict_h2c(&mut self, enabled: bool) {
        self.strict_h2c = enabled;
    }
    fn open_inner(
        data_dir: String,
        cache_dir: String,
        injected: Option<Arc<dyn Remote>>,
    ) -> Result<Self> {
        let data = directory(data_dir)?;
        let cache = directory(cache_dir)?;
        let blobs = cache.join("blobs");
        if data.starts_with(&blobs) {
            return Err(SsyncError::InvalidArgument(
                "index inside blob store".into(),
            ));
        }
        for dir in [&data, &cache] {
            for name in LEGACY {
                if leaf(&dir.join(name))?.is_some() {
                    return Err(SsyncError::Corrupt(format!(
                        "{name} from an unencrypted pre-release build is present; move it away"
                    )));
                }
            }
        }
        let mut locks = vec![OwnedDirectory::open(&data, false)?];
        if cache != data {
            locks.push(OwnedDirectory::open(&cache, true)?);
        }
        // Opening never queries the encrypted store. Configured = header and store.db.
        let configured = if store_exists(&data)? {
            read_header(&data)?
        } else {
            // Reject a link or special file, but leave orphan bytes for explicit configure.
            regular_file_exists(&data, HEADER)?;
            None
        };
        // All private writes use the top level of an owned directory. Cleanup does
        // not require the store key and never follows a link or touches another name.
        for dir in [&data, &cache] {
            for lock in &locks {
                lock.check()?;
            }
            for entry in fs::read_dir(dir)? {
                let entry = entry?;
                let name = entry.file_name();
                let name = name.to_string_lossy();
                // Only a configured pair can replay a staged use handoff.
                // Preserve that store's receipts and its hot rollback journal.
                if dir == &data
                    && configured.is_some()
                    && name.starts_with(uses::PREFIX)
                    && uses::name(&data.join(STORE))?.is_some_and(|u| {
                        name == u || name.strip_suffix("-journal") == Some(u.as_str())
                    })
                {
                    continue;
                }
                if name.starts_with(".ssync-")
                    && name != ".ssync-vault.lock"
                    && leaf(&entry.path())?.is_some_and(|m| m.is_file())
                {
                    remove_file(&entry.path())?;
                }
            }
        }
        Ok(Self {
            inner: Arc::new(Mutex::new(Shell {
                locks,
                epoch: 0,
                data,
                blobs,
                configured,
                pending: None,
                session: None,
                last_session: None,
                closing: None,
                draining: None,
            })),
            injected,
            strict_h2c: false,
            owner: std::process::id(),
            space: Default::default(),
            blob_reads: Default::default(),
            lane: Default::default(),
            limits: Default::default(),
            trust: Default::default(),
            bootstrap: Default::default(),
            gc_declaration: Default::default(),
            queue_cleanup: Default::default(),
        })
    }
    fn process_guard(&self) -> Result<MutexGuard<'_, Shell>> {
        if self.owner != std::process::id() {
            return Err(SsyncError::Io("inherited vault handle".into()));
        }
        self.inner
            .lock()
            .map_err(|_| SsyncError::Io("vault mutex poisoned".into()))
    }
    fn guard(&self) -> Result<MutexGuard<'_, Shell>> {
        let guard = self.process_guard()?;
        guard.check_directories()?;
        Ok(guard)
    }
    fn matching_session(&self, id: &Arc<()>) -> Result<Unlocked<'_>> {
        let g = self.process_guard()?;
        if !g
            .session
            .as_ref()
            .is_some_and(|s| Arc::ptr_eq(id, &s.session_id))
        {
            return Err(SsyncError::Locked);
        }
        Ok(Unlocked(g))
    }
    fn checked_session(&self, id: &Arc<()>) -> Result<Unlocked<'_>> {
        let g = self.matching_session(id)?;
        g.0.check_directories()?;
        Ok(g)
    }
    fn unlocked(&self) -> Result<Unlocked<'_>> {
        let g = self.process_guard()?;
        let state = g.state();
        if state == VaultState::Locked {
            return Err(SsyncError::Locked);
        }
        g.check_directories()?;
        if state == VaultState::NotConfigured {
            return Err(SsyncError::NotConfigured);
        }
        Ok(Unlocked(g))
    }
    /// Check identity even for an injected remote reused across configure or lock/unlock.
    fn resume(&self, request: &Request) -> Result<Unlocked<'_>> {
        let s = self.checked_session(&request.session)?;
        if request.epoch != s.0.epoch && !matches!(request.scope, RequestScope::FixedReader) {
            return Err(SsyncError::Cancelled);
        }
        s.check_scope(&request.scope)?;
        Ok(s)
    }
    /// Keep retries above request admission. A disconnect (or the retry
    /// delay) can span a lock or configure, just like a successful reply.
    /// Injected remotes are called once, as before. Keep remote errors distinct
    /// from admission failures so pin downloads can recognize per-file errors.
    fn remote_read<T>(
        &self,
        check: impl Fn() -> Result<()>,
        mut send: impl FnMut() -> RemoteResult<T>,
    ) -> Result<RemoteResult<T>> {
        self.remote_read_checked(check, || Ok(send()))
    }
    fn remote_read_checked<T>(
        &self,
        check: impl Fn() -> Result<()>,
        send: impl FnMut() -> Result<RemoteResult<T>>,
    ) -> Result<RemoteResult<T>> {
        self.remote_read_backoff(
            check,
            |delay| {
                std::thread::sleep(delay);
                Ok(())
            },
            send,
        )
    }
    /// [`Vault::remote_read_checked`] with an interruptible retry backoff: a
    /// cancelled `sleep` ends the retry loop at once with its error.
    fn remote_read_backoff<T>(
        &self,
        check: impl Fn() -> Result<()>,
        sleep: impl Fn(std::time::Duration) -> Result<()>,
        mut send: impl FnMut() -> Result<RemoteResult<T>>,
    ) -> Result<RemoteResult<T>> {
        let mut retries = if self.injected.is_some() { 0 } else { 3 };
        let mut delay = std::time::Duration::from_millis(100);
        loop {
            check()?;
            let reply = send()?;
            check()?;
            if retries == 0 || !matches!(reply, Err(RemoteError::Network(_))) {
                return Ok(reply);
            }
            retries -= 1;
            sleep(delay)?;
            delay *= 2;
        }
    }
    pub fn state(&self) -> VaultState {
        match self.process_guard() {
            Err(_) => VaultState::Locked,
            Ok(g) => g.state(),
        }
    }
    pub fn probe_server(&self, url: String, token: String) -> Result<ServerInfo> {
        let (remote, _) = endpoint(&self.injected, url, &Zeroizing::new(token), self.strict_h2c)?;
        let s = self.remote_read(|| Ok(()), || remote.stats())??;
        s.try_into()
    }
    pub fn configure(&self, url: String, token: String, device_name: String) -> Result<()> {
        self.configure_inner(url, token, device_name, None)
    }
    pub fn configure_interruptible(
        &self,
        url: String,
        token: String,
        device_name: String,
        stop: Arc<ssync_net::TransportInterrupt>,
    ) -> Result<()> {
        self.configure_inner(url, token, device_name, Some(stop))
    }
    fn configure_inner(
        &self,
        url: String,
        token: String,
        device_name: String,
        stop: Option<Arc<ssync_net::TransportInterrupt>>,
    ) -> Result<()> {
        let token = Zeroizing::new(token);
        let (epoch, session_id, before) = {
            let g = self.guard()?;
            if g.configured.is_some() && g.session.is_none() {
                return Err(SsyncError::Locked);
            }
            (
                g.epoch,
                g.session.as_ref().map(|s| s.session_id.clone()),
                g.configured.clone(),
            )
        };
        let (remote, url) = endpoint(&self.injected, url, &token, self.strict_h2c)?;
        let check = |g: &Shell| {
            if stop.as_ref().is_some_and(|s| s.is_interrupted()) {
                return Err(SsyncError::Cancelled);
            }
            if g.epoch == epoch && g.configured == before {
                return Ok(());
            }
            if session_id.as_ref().is_some_and(|id| {
                !g.session
                    .as_ref()
                    .is_some_and(|s| Arc::ptr_eq(&s.session_id, id))
            }) {
                Err(SsyncError::Locked)
            } else {
                Err(SsyncError::Cancelled)
            }
        };
        let fetch = stop.as_ref().and_then(|s| remote.disposable(s.clone()));
        let fetch = fetch.as_ref().unwrap_or(&remote);
        let fetched = self.remote_read(|| check(&*self.process_guard()?), || fetch.get_vault())?;
        // Serialize publication, not the probe: a blocked old probe must not
        // prevent a newer configure from winning and cancelling it.
        let _gc = self
            .gc_declaration
            .lock()
            .map_err(|_| SsyncError::Io("GC declaration mutex poisoned".into()))?;
        let lane = self.lane()?;
        let mut g = self.process_guard()?;
        check(&g)?;
        g.check_directories()?;
        let bytes = fetched?.ok_or(SsyncError::NotFound)?.bytes;
        let header = VaultHeader::from_json(&bytes)?;
        if g.configured.is_none() {
            // Leftovers of an interrupted first unlock or reset. Nothing is kept on disk until
            // the first successful unlock proves the key.
            remove_file(&g.data.join(HEADER))?;
            remove_store(&g.data)?;
            g.session = None;
            g.epoch += 1;
            g.pending = Some(Pending {
                url,
                token,
                device: device_name,
                header: header.to_json()?,
            });
            return Ok(());
        }
        let Some(session) = g.session.as_mut() else {
            return Err(SsyncError::Locked);
        };
        header.verify_with_master_key(session.master()?, session.header()?.vault_id())?;
        let bytes = header.to_json()?;
        self.write_job(
            lane,
            Unlocked(g),
            work::Job::Mutation,
            |disk, stop| {
                // Recycling ran outside the shell. Publish the bounded settings
                // transaction, header and epoch together, serialized with lock().
                let mut shell = self.guard()?;
                work::check(stop)?;
                check(&shell)?;
                let tx = disk.db.transaction()?;
                tx.execute(
                    "UPDATE config SET url=?,token=?,device=?",
                    params![url, token.as_str(), device_name],
                )?;
                checkpoint::rotate_gc_generation(&tx)?;
                // A new authenticated wrap remains valid with the old endpoint if COMMIT fails.
                write_header(&shell.data, &bytes)?;
                shell.configured = Some(bytes);
                let s = shell.session.as_mut().ok_or(SsyncError::Locked)?;
                let remote = remote.disposable(s.transfers.1.clone()).unwrap_or(remote);
                let config = s.config.as_mut().ok_or(SsyncError::Locked)?;
                config.0 = header;
                tx.commit()?;
                config.1 = remote;
                shell.epoch += 1;
                Ok(())
            },
            |_, ()| Ok(()),
        )
    }
    // Caller owns the writer lane. Do not open another keyed session while
    // out-of-shell work from a previous one is still draining.
    fn opening(&self) -> Result<MutexGuard<'_, Shell>> {
        let g = self.guard()?;
        if g.session.is_none()
            && let Some(pool) = g.draining.clone()
        {
            drop(g);
            pool.wait();
            return self.guard();
        }
        Ok(g)
    }
    fn unlock_with(
        &self,
        from_wrap: bool,
        credential: impl FnOnce(&VaultHeader) -> Result<MasterKey>,
    ) -> Result<()> {
        let lane = self.lane()?;
        let mut g = self.opening()?;
        // Move the credential under the guard even on header/length errors.
        // Calling the FnOnce consumes its zeroizing input before publication.
        let open = credential;
        g.reload_locked_header()?;
        let header = VaultHeader::from_json(g.header_bytes()?)?;
        let key = open(&header)?;
        let fresh = g.session.is_none();
        g.unlock(&self.injected, key, from_wrap, self.strict_h2c)?;
        if fresh {
            space::reset_reserve(&self.space);
        }
        let id = g
            .session
            .as_ref()
            .ok_or(SsyncError::Locked)?
            .session_id
            .clone();
        drop(g);
        drop(lane);
        if fresh {
            self.recover(id)?;
        }
        Ok(())
    }
    pub fn unlock_with_password(&self, password: String) -> Result<()> {
        let pw = Zeroizing::new(password);
        self.unlock_with(true, move |h| Ok(h.open_with_password(&pw)?))
    }
    pub fn unlock_with_recovery_key(&self, recovery_key: String) -> Result<()> {
        let text = Zeroizing::new(recovery_key);
        self.unlock_with(true, move |h| {
            Ok(h.open_with_recovery_key(&RecoveryKey::parse(&text)?)?)
        })
    }
    /// The caller owns (and must protect and erase) the returned key bytes.
    pub fn export_session_key(&self) -> Result<Vec<u8>> {
        Ok(self.unlocked()?.master()?.as_bytes().to_vec())
    }
    pub fn unlock_with_session_key(&self, key: Vec<u8>) -> Result<()> {
        self.unlock_session_input(Zeroizing::new(key))
    }
    pub fn unlock_session_input(&self, key: impl AsRef<[u8]>) -> Result<()> {
        self.unlock_with(false, move |_| {
            Ok(MasterKey::from_bytes(key.as_ref().try_into().map_err(
                |_| SsyncError::InvalidArgument("session key length".into()),
            )?))
        })
    }
    pub fn lock(&self) -> Result<()> {
        // Lock must forget the keys even after a directory has moved.
        // Even without a session, retire the epoch: an earlier configure
        // may still be waiting for its header before cleaning up a first setup.
        self.close_session(self.process_guard()?)
    }
    fn close_session(&self, mut g: MutexGuard<'_, Shell>) -> Result<()> {
        let active = g.session.as_ref().and_then(|s| s.active.as_ref());
        if active
            .map(|a| &a.fence)
            .or(g.closing.as_ref())
            .is_some_and(|f| f.held_by_caller())
        {
            return Err(SsyncError::Io(
                "cannot lock from inside a vault writer callback".into(),
            ));
        }
        self.retire_session(&mut g);
        let closing = g.closing.clone();
        let draining = g.draining.clone();
        drop(g);
        if let Some(pool) = draining {
            pool.wait();
        }
        if let Some(fence) = closing {
            #[cfg(test)]
            tests::joining_writer();
            drop(
                fence
                    .closed
                    .read()
                    .map_err(|_| SsyncError::Io("writer close poisoned".into()))?,
            );
        }
        Ok(())
    }
    fn retire_session(&self, g: &mut Shell) {
        if let Some(active) = g.session.as_ref().and_then(|s| s.active.as_ref()) {
            active.cancel();
            g.closing = Some(active.fence.clone());
        }
        g.epoch += 1;
        space::reset_reserve(&self.space);
        // Trusting a checkpoint publisher is an explicit per-session decision:
        // after a lock, the next session must opt in again.
        self.trust
            .store(false, std::sync::atomic::Ordering::Release);
        g.retire_queries();
        g.pending = None;
        g.session = None;
    }
    /// Operator consent, for this session only, to let an empty catalog
    /// install a *verified* server checkpoint instead of replaying the whole
    /// log. The verification is independent (M-checkpoint trust): consent
    /// only decides whether the hint may be consulted at all. Default off;
    /// reset by `lock` and `reset`.
    pub fn set_checkpoint_trust(&self, allow: bool) {
        self.trust
            .store(allow, std::sync::atomic::Ordering::Release);
    }
    /// The current session's checkpoint-trust consent. `false` until
    /// [`Vault::set_checkpoint_trust`] is called in this session.
    pub fn checkpoint_trust(&self) -> bool {
        self.trust.load(std::sync::atomic::Ordering::Acquire)
    }
    pub fn set_space_reserve(&self, bytes: u64) -> Result<()> {
        let _session = self.unlocked()?;
        self.space
            .lock()
            .map_err(|_| SsyncError::Io("space budget poisoned".into()))?
            .reserve = bytes;
        Ok(())
    }
    pub fn reset(&self) -> Result<()> {
        let _lane = self.lane()?;
        let mut g = self.guard()?;
        g.epoch += 1;
        let draining = g.retire_queries();
        g.session = None;
        g.last_session = None;
        g.pending = None;
        // A fresh vault starts without any trust decision.
        self.trust
            .store(false, std::sync::atomic::Ordering::Release);
        // Header first: without it the vault is not configured, whatever else survives.
        remove_file(&g.data.join(HEADER))?;
        g.configured = None;
        sync_dir(&g.data)?;
        let blobs = g.blobs.clone();
        let cache_fd = g.cache_fd()?;
        let data = g.data.clone();
        // Keep the mutation lane, not the session mutex, during the sweep.
        // Readers can already see NotConfigured; unlock/configure serialize
        // their publications on the lane.
        drop(g);
        if let Some(pool) = draining {
            pool.wait();
        }
        Disk::reset_blobs(&cache_fd, &blobs)?;
        remove_store(&data)
    }
    pub fn wait_for_changes(&self, timeout_s: u32) -> Result<bool> {
        let (request, cursor) = {
            let g = self.unlocked()?;
            if timeout_s > 60 {
                return Err(SsyncError::InvalidArgument(
                    "timeout exceeds 60 seconds".into(),
                ));
            }
            (g.request()?, g.cursor()?)
        };
        let head = self.remote_read(
            || {
                if self.resume(&request)?.cursor()? == cursor {
                    Ok(())
                } else {
                    Err(SsyncError::Cancelled)
                }
            },
            || request.remote.wait_log(cursor, timeout_s),
        )?;
        let g = self.resume(&request)?;
        if g.cursor()? != cursor {
            return Err(SsyncError::Cancelled);
        }
        let head = head?;
        if head < cursor {
            return Err(SsyncError::Protocol("server head moved backwards".into()));
        }
        Ok(head > cursor)
    }

    fn queue_cleanup_slot(queue: QueueKind) -> usize {
        match queue {
            QueueKind::Transfer => 0,
            QueueKind::Export => 1,
        }
    }

    pub(crate) fn record_queue_cleanup_failure(
        &self,
        queue: QueueKind,
        primary: &SsyncError,
        cleanup: &SsyncError,
    ) {
        if let Ok(mut slots) = self.queue_cleanup.lock() {
            slots[Self::queue_cleanup_slot(queue)] = Some(QueueCleanupDiagnostic {
                queue,
                cleanup_error: CleanupFailureKind::from_error(cleanup),
                primary_cancelled: matches!(primary, SsyncError::Cancelled),
            });
        }
    }

    pub(crate) fn clear_queue_cleanup_diagnostic(&self, queue: QueueKind) {
        if let Ok(mut slots) = self.queue_cleanup.lock() {
            slots[Self::queue_cleanup_slot(queue)] = None;
        }
    }

    /// Diagnostic ownership: a retired session may still publish its cleanup
    /// failure while no newer session has taken the vault — its durable
    /// `Running` rows are still the queue's latest state and the diagnostic
    /// stays useful — but never once a newer session owns it, and a stale
    /// clear must never erase a newer session's slot. Ownership is the last
    /// installed session token: it survives `lock` (still no newer owner), is
    /// replaced at the next unlock, and ends at `reset`; a same-session epoch
    /// change (`configure`, `change_password`) does not affect it. Deciding
    /// under the same shell guard `lock`/`unlock` use to swap sessions makes
    /// the check and the slot write atomic with ownership publication. Lock
    /// order is `inner` then `queue_cleanup`; nothing takes them in reverse.
    fn cleanup_owned(g: &Shell, request: &Request) -> bool {
        g.last_session
            .as_ref()
            .is_some_and(|id| Arc::ptr_eq(&request.session, id))
    }

    /// [`Vault::record_queue_cleanup_failure`] behind the ownership fence.
    pub(crate) fn record_queue_cleanup_failure_owned(
        &self,
        request: &Request,
        queue: QueueKind,
        primary: &SsyncError,
        cleanup: &SsyncError,
    ) {
        if let Ok(g) = self.process_guard()
            && Self::cleanup_owned(&g, request)
        {
            self.record_queue_cleanup_failure(queue, primary, cleanup);
        }
    }

    /// [`Vault::clear_queue_cleanup_diagnostic`] behind the ownership fence.
    pub(crate) fn clear_queue_cleanup_diagnostic_owned(&self, request: &Request, queue: QueueKind) {
        if let Ok(g) = self.process_guard()
            && Self::cleanup_owned(&g, request)
        {
            self.clear_queue_cleanup_diagnostic(queue);
        }
    }

    /// Returns the last secondary cleanup diagnostic for `queue`, if an
    /// interrupted run failed to reset `Running` rows back to `Queued`.
    pub fn last_queue_cleanup_diagnostic(
        &self,
        queue: QueueKind,
    ) -> Option<QueueCleanupDiagnostic> {
        self.queue_cleanup
            .lock()
            .ok()
            .and_then(|slots| slots[Self::queue_cleanup_slot(queue)].clone())
    }

    /// Takes and clears the last secondary cleanup diagnostic for `queue`.
    pub fn take_queue_cleanup_diagnostic(
        &self,
        queue: QueueKind,
    ) -> Option<QueueCleanupDiagnostic> {
        self.queue_cleanup
            .lock()
            .ok()
            .and_then(|mut slots| slots[Self::queue_cleanup_slot(queue)].take())
    }

    /// Prune orphaned local frame payloads (`seen.payload`, `version_frames`, `version_blobs`,
    /// `upload_fingerprints`), merge fragmented FTS5 trigram segments, checkpoint WAL, and run
    /// SQLCipher `VACUUM` on `store.db` under exclusive writer + reader quiescence.
    /// Zero live data, version history entries, or remote state is deleted.
    pub fn compact_local_store(&self) -> Result<LocalCompactionReport> {
        let _lane = self.lane()?;
        let mut g = loop {
            let g = self.unlocked()?;
            if !g.queries.has_busy() {
                g.queries.drain_idle_for_vacuum();
                break g;
            }
            let pool = g.queries.clone();
            drop(g);
            pool.wait();
        };

        let store_bytes = |base: &Path| -> u64 {
            ["", "-wal", "-shm", "-journal"]
                .into_iter()
                .map(|suffix| {
                    let mut os = base.as_os_str().to_os_string();
                    os.push(suffix);
                    fs::metadata(PathBuf::from(os)).map_or(0, |m| m.len())
                })
                .sum()
        };

        let bytes_before = store_bytes(&g.index_path);
        let mut pruned_frames = 0u64;
        {
            let tx = g.db.transaction()?;
            pruned_frames += tx.execute(
                "UPDATE seen SET payload=NULL WHERE payload IS NOT NULL AND NOT EXISTS(SELECT 1 FROM nodes WHERE src=seen.seq)",
                [],
            )? as u64;
            if history::has_history_tables(&tx)? {
                pruned_frames += tx.execute(
                    "DELETE FROM version_frames WHERE seq NOT IN (SELECT DISTINCT src_seq FROM node_versions WHERE kind=2)",
                    [],
                )? as u64;
                if history::has_version_blobs_table(&tx)? {
                    tx.execute(
                        "DELETE FROM version_blobs WHERE NOT EXISTS (
                            SELECT 1 FROM node_versions v
                            WHERE v.node = version_blobs.node AND v.ver_seq = version_blobs.ver_seq
                         )",
                        [],
                    )?;
                }
            }
            let has_fp: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='upload_fingerprints')",
                [],
                |r| r.get(0),
            )?;
            if has_fp {
                tx.execute(
                    "DELETE FROM upload_fingerprints WHERE NOT EXISTS (
                        SELECT 1 FROM nodes n WHERE n.id = upload_fingerprints.node AND n.seq = upload_fingerprints.seq AND n.visible = 1
                     )",
                    [],
                )?;
            }
            tx.execute("INSERT INTO names(names) VALUES('optimize')", [])?;
            tx.commit()?;
        }
        g.db.execute_batch(
            "PRAGMA wal_checkpoint(TRUNCATE);
             VACUUM;
             PRAGMA wal_checkpoint(TRUNCATE);",
        )?;
        let bytes_after = store_bytes(&g.index_path);
        Ok(LocalCompactionReport {
            bytes_before,
            bytes_after,
            reclaimed_bytes: bytes_before.saturating_sub(bytes_after),
            pruned_frames,
        })
    }
}

#[cfg(test)]
mod strict_h2c_tests {
    use super::*;

    #[test]
    fn endpoint_and_unlock_strict_h2c_policy_and_wiring() {
        let token = "x".repeat(32);

        // Cleartext http:// selects h2c when requested and leaves it off by default.
        let (_, http_url) = endpoint(&None, "http://127.0.0.1:9".into(), &token, true).unwrap();
        assert_eq!(http_url, "http://127.0.0.1:9/v1");
        let (_, http_default) =
            endpoint(&None, "http://127.0.0.1:9".into(), &token, false).unwrap();
        assert_eq!(http_default, "http://127.0.0.1:9/v1");

        // The Arc<dyn Remote> endpoint() returns cannot show h2c, so observe the
        // concrete HttpRemote it forwards into every session config. The accessor
        // is gated behind the test-only async-fixture feature.
        let (http_strict, strict_url) =
            strict_http_remote("http://127.0.0.1:9", &token, true).unwrap();
        assert_eq!(strict_url, "http://127.0.0.1:9/v1");
        assert!(http_strict.strict_h2c());
        let (http_plain, _) = strict_http_remote("http://127.0.0.1:9", &token, false).unwrap();
        assert!(!http_plain.strict_h2c());
        let (https_plain, _) =
            strict_http_remote("https://example.invalid", &token, false).unwrap();
        assert!(!https_plain.strict_h2c());
        assert!(matches!(
            strict_http_remote("https://example.invalid", &token, true),
            Err(SsyncError::InvalidArgument(_))
        ));

        // HTTPS never downgrades or accepts strict_h2c.
        assert!(matches!(
            endpoint(&None, "https://example.invalid".into(), &token, true),
            Err(SsyncError::InvalidArgument(_))
        ));
        assert!(endpoint(&None, "https://example.invalid".into(), &token, false).is_ok());

        // Injected remotes are returned unchanged regardless of strict_h2c.
        let mem: Arc<dyn Remote> = Arc::new(ssync_net::MemoryRemote::new());
        let (got, got_url) = endpoint(
            &Some(mem.clone()),
            "http://127.0.0.1:9".into(),
            &token,
            true,
        )
        .unwrap();
        assert!(Arc::ptr_eq(&got, &mem));
        assert_eq!(got_url, "http://127.0.0.1:9");

        // Vault defaults strict_h2c=false and updates via set_strict_h2c.
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let cache = dir.path().join("cache");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&cache).unwrap();
        let mut vault = Vault::open(
            data.to_string_lossy().into_owned(),
            cache.to_string_lossy().into_owned(),
        )
        .unwrap();
        assert!(!vault.strict_h2c);
        vault.set_strict_h2c(true);
        assert!(vault.strict_h2c);

        // Shell::unlock rejects strict_h2c on https:// before opening a session,
        // and wires strict_h2c on http:// into the session config.
        let (header, master, _) = VaultHeader::create("test-password").unwrap();
        let master_copy = MasterKey::from_bytes(master.as_bytes());
        let header_bytes = header.to_json().unwrap();
        let mut g = vault.inner.lock().unwrap();
        g.pending = Some(Pending {
            url: "https://example.invalid/v1".into(),
            token: Zeroizing::new(token.clone()),
            device: "dev".into(),
            header: header_bytes.clone(),
        });
        assert!(matches!(
            g.unlock(&None, master_copy, true, true),
            Err(SsyncError::InvalidArgument(_))
        ));
        assert!(g.session.is_none());

        g.pending = Some(Pending {
            url: "http://127.0.0.1:9/v1".into(),
            token: Zeroizing::new(token),
            device: "dev".into(),
            header: header_bytes,
        });
        g.unlock(&None, master, true, true).unwrap();
        assert!(g.session.is_some());
        drop(g);
        drop(vault);
    }
}
