//! Daemon bridge for Core's durable upload queue. Source paths and inode identity are
//! stored only in an independently SQLCipher-encrypted, owner-only daemon database.
//!
//! Ownership across two stores: Core owns `transfer_jobs`; this file owns the source
//! associations. An association is bound to the *job instance*, not the job number:
//! Core mints a random node id at enqueue and that id must match before a source is
//! served, so a job number reused after the Core store is recreated never rebinds a
//! stale path. A single durable intent recorded before enqueue lets the host recover
//! the association if Core committed but the helper died before confirming it. An
//! association whose Core row vanished is pruned before the next run.
use super::{Daemon, explorer, preflight::local_path};
use crate::{error::invalid, events::event};
use anyhow::{Result, ensure};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde_json::{Value, json};
use ssync_core::{
    ByteSource, CancelToken, ConflictPolicy, NetworkClass, PolicyBlock, SsyncError, TimeWindow,
    TransferJob, TransferPolicy, TransferRunOptions, TransferState, UploadBusyPolicy,
};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

/// The host-owned association store and its SQLite sidecars. Same lifetime as Core's store.
pub(crate) const SOURCE_DB: &str = "transfer-sources.db";
pub(crate) fn forget_sources(dir: &Path) -> Result<()> {
    for name in [
        SOURCE_DB.to_owned(),
        format!("{SOURCE_DB}-wal"),
        format!("{SOURCE_DB}-shm"),
        format!("{SOURCE_DB}-journal"),
    ] {
        match fs::remove_file(dir.join(name)) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            r => r?,
        }
    }
    Ok(())
}
/// The association cannot be served; the user must pick the file again.
fn reselect() -> SsyncError {
    SsyncError::InvalidArgument("upload source is no longer available; reselect it".into())
}
/// The association store cannot be authenticated for this vault. Typed, not `internal`:
/// nothing is queued in Core and the remedy is a local reset.
fn foreign_store() -> anyhow::Error {
    SsyncError::Corrupt("upload source associations cannot be read for this vault".into()).into()
}
pub(crate) fn busy() -> anyhow::Error {
    SsyncError::Conflict("a durable transfer run is already active".into()).into()
}

#[derive(Clone)]
struct SourceIdentity {
    path: PathBuf,
    dev: u64,
    ino: u64,
    size: u64,
    mtime_s: i64,
    mtime_ns: i64,
    ctime_s: i64,
    ctime_ns: i64,
}
impl SourceIdentity {
    #[cfg(not(windows))]
    fn from_path(path: &Path, private: &Path) -> Result<Self> {
        let file = open_source(path, private)?;
        let m = file.metadata()?;
        ensure!(m.is_file(), "source is not a regular file");
        Ok(Self {
            path: path.to_owned(),
            dev: m.dev(),
            ino: m.ino(),
            size: m.len(),
            mtime_s: m.mtime(),
            mtime_ns: m.mtime_nsec(),
            ctime_s: m.ctime(),
            ctime_ns: m.ctime_nsec(),
        })
    }
    #[cfg(not(windows))]
    fn validate(&self, file: &File) -> Result<()> {
        let m = file.metadata()?;
        ensure!(
            m.is_file()
                && (
                    m.dev(),
                    m.ino(),
                    m.len(),
                    m.mtime(),
                    m.mtime_nsec(),
                    m.ctime(),
                    m.ctime_nsec()
                ) == (
                    self.dev,
                    self.ino,
                    self.size,
                    self.mtime_s,
                    self.mtime_ns,
                    self.ctime_s,
                    self.ctime_ns
                ),
            "upload source changed; reselect it"
        );
        Ok(())
    }
    #[cfg(windows)]
    fn from_path(path: &Path, private: &Path) -> Result<Self> {
        let file = open_source(path, private)?;
        let i = ssync_win32::file_info(&file)?;
        Ok(Self {
            path: path.to_owned(),
            dev: i.dev,
            ino: i.ino,
            size: i.size,
            mtime_s: i.mtime_100ns / 10_000_000 - 11_644_473_600,
            mtime_ns: i.mtime_100ns % 10_000_000 * 100,
            ctime_s: i.ctime_100ns / 10_000_000,
            ctime_ns: i.ctime_100ns % 10_000_000 * 100,
        })
    }
    #[cfg(windows)]
    fn validate(&self, file: &File) -> Result<()> {
        let i = ssync_win32::file_info(file)?;
        ensure!(
            i.is_file
                && !i.is_reparse
                && (i.dev, i.ino, i.size, i.mtime_100ns, i.ctime_100ns)
                    == (
                        self.dev,
                        self.ino,
                        self.size,
                        (self.mtime_s + 11_644_473_600) * 10_000_000 + self.mtime_ns / 100,
                        self.ctime_s * 10_000_000 + self.ctime_ns / 100
                    ),
            "upload source changed; reselect it"
        );
        Ok(())
    }
    fn open(&self, private: &Path) -> Result<File> {
        let file = open_source(&self.path, private)?;
        self.validate(&file)?;
        Ok(file)
    }
}
#[cfg(not(windows))]
fn open_source(path: &Path, private: &Path) -> Result<File> {
    let fd = rustix::fs::open(
        path,
        rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK,
        rustix::fs::Mode::empty(),
    )?;
    let file = File::from(fd);
    let named = path.canonicalize()?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && !named.starts_with(private),
        "invalid upload source"
    );
    let named_meta = named.metadata()?;
    ensure!(
        (meta.dev(), meta.ino()) == (named_meta.dev(), named_meta.ino()),
        "upload source changed"
    );
    Ok(file)
}
#[cfg(windows)]
use super::files::open_source;
struct VerifiedFile {
    file: File,
    identity: SourceIdentity,
}
impl ByteSource for VerifiedFile {
    fn len(&self) -> ssync_core::Result<u64> {
        Ok(self.identity.size)
    }
    fn read(&self, offset: u64, len: u32) -> ssync_core::Result<Vec<u8>> {
        self.identity.validate(&self.file).map_err(|_| reselect())?;
        let mut file = self.file.try_clone().map_err(io_error)?;
        file.seek(SeekFrom::Start(offset)).map_err(io_error)?;
        let mut bytes = vec![0; len as usize];
        file.read_exact(&mut bytes).map_err(io_error)?;
        self.identity.validate(&self.file).map_err(|_| reselect())?;
        Ok(bytes)
    }
}
fn io_error(e: std::io::Error) -> SsyncError {
    SsyncError::Io(e.to_string())
}

/// Only associations whose Core job is alive *and* was created with the same random node id.
struct Sources {
    private: PathBuf,
    entries: HashMap<u64, SourceIdentity>,
}
impl ssync_core::TransferSources for Sources {
    fn open<'s>(&'s self, job: u64) -> ssync_core::Result<Box<dyn ByteSource + 's>> {
        let identity = self.entries.get(&job).ok_or_else(reselect)?.clone();
        let file = identity.open(&self.private).map_err(|_| reselect())?;
        Ok(Box::new(VerifiedFile { file, identity }))
    }
}
struct Progress<'a>(&'a DurableLane);
impl ssync_core::TransferProgress for Progress<'_> {
    fn on_progress(&self, done: u64, total: u64) {
        // Core reports the group's aggregate, not the last source opened.
        let _ = self.0.local(|| {
            event(
                "durable_transfer_progress",
                json!({"bytes_done":done,"bytes_total":total}),
            );
            Ok(())
        });
    }
}

/// Opens (creating on first use) and authenticates the association store for this vault.
/// An existing store that another key must open is unusable: it is discarded only when
/// Core holds no transfer job it could describe, otherwise the failure is typed.
fn source_db(d: &Daemon) -> Result<Connection> {
    let c = d.state.credentials()?;
    let path = d.state.dir.join(SOURCE_DB);
    let mut fresh = false;
    if !path.exists() {
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        }
        fresh = true;
    }
    let open = || -> Result<Connection> {
        ssync_core::open_encrypted(
            &path,
            &c.master.local_key(),
            OpenFlags::SQLITE_OPEN_READ_WRITE,
        )
        .map_err(|_| foreign_store())?
        .ok_or_else(foreign_store)
    };
    let db = match open() {
        Ok(db) => db,
        Err(_) if !fresh && d.state.vault.transfer_list(0, 1)?.is_empty() => {
            // Left over from a reset that died between Core's store removal and ours.
            forget_sources(&d.state.dir)?;
            return source_db(d);
        }
        Err(e) => return Err(e),
    };
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
         CREATE TABLE IF NOT EXISTS sources (
            job INTEGER PRIMARY KEY,
            node BLOB,
            path TEXT NOT NULL, dev INTEGER NOT NULL, ino INTEGER NOT NULL, size INTEGER NOT NULL,
            mtime_s INTEGER NOT NULL, mtime_ns INTEGER NOT NULL, ctime_s INTEGER NOT NULL, ctime_ns INTEGER NOT NULL);
         CREATE TABLE IF NOT EXISTS enqueue_intent (
            after_job INTEGER PRIMARY KEY,
            path TEXT NOT NULL, dev INTEGER NOT NULL, ino INTEGER NOT NULL, size INTEGER NOT NULL,
            mtime_s INTEGER NOT NULL, mtime_ns INTEGER NOT NULL, ctime_s INTEGER NOT NULL, ctime_ns INTEGER NOT NULL);",
    )?;
    // The first preview schema had no node binding. Those rows describe no verified job
    // instance: move them aside so they are never served, and never silently rebind.
    let legacy: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='sources') AND NOT EXISTS(SELECT 1 FROM pragma_table_info('sources') WHERE name='node')",
        [],
        |r| r.get(0),
    )?;
    if legacy {
        let tx = db.unchecked_transaction()?;
        tx.execute_batch("DROP TABLE IF EXISTS sources_legacy")?;
        tx.execute_batch("ALTER TABLE sources RENAME TO sources_legacy")?;
        tx.execute_batch("CREATE TABLE sources (
            job INTEGER PRIMARY KEY,
            node BLOB,
            path TEXT NOT NULL, dev INTEGER NOT NULL, ino INTEGER NOT NULL, size INTEGER NOT NULL,
            mtime_s INTEGER NOT NULL, mtime_ns INTEGER NOT NULL, ctime_s INTEGER NOT NULL, ctime_ns INTEGER NOT NULL)")?;
        tx.commit()?;
    }
    let vault = hex::encode(c.id);
    let bound: Option<String> = db
        .query_row("SELECT value FROM meta WHERE key='vault_id'", [], |r| {
            r.get(0)
        })
        .optional()?;
    match bound {
        None => {
            db.execute("INSERT INTO meta VALUES ('vault_id', ?1)", [&vault])?;
        }
        Some(v) if v != vault => {
            // Same key, different header: nothing here can describe this store's jobs.
            let tx = db.unchecked_transaction()?;
            tx.execute_batch("DELETE FROM sources; DELETE FROM enqueue_intent;")?;
            tx.execute("UPDATE meta SET value=?1 WHERE key='vault_id'", [&vault])?;
            tx.commit()?;
        }
        Some(_) => (),
    }
    // SQLCipher's public 16-byte salt distinguishes replacement stores even with the
    // same vault key. An old enqueue intent must never attach to a replacement row.
    let mut salt = [0; 16];
    #[cfg(unix)]
    File::open(d.state.dir.join("store.db"))?.read_exact(&mut salt)?;
    #[cfg(windows)]
    ssync_win32::open_file_nofollow_ro(&d.state.dir.join("store.db"))?.read_exact(&mut salt)?;
    let salt = hex::encode(salt);
    let tx = db.unchecked_transaction()?;
    let previous: Option<String> = tx
        .query_row("SELECT value FROM meta WHERE key='core_store'", [], |r| {
            r.get(0)
        })
        .optional()?;
    if previous.as_ref().is_some_and(|previous| previous != &salt) {
        tx.execute_batch("DELETE FROM sources; DELETE FROM enqueue_intent;")?;
    }
    tx.execute(
        "INSERT OR REPLACE INTO meta VALUES ('core_store', ?1)",
        [&salt],
    )?;
    tx.commit()?;
    Ok(db)
}

fn finish_enqueue(db: &Connection, job: Option<&TransferJob>) -> Result<()> {
    let tx = db.unchecked_transaction()?;
    if let Some(job) = job {
        let node = explorer::id(&job.node_id)?;
        tx.execute(
            "INSERT INTO sources(job,node,path,dev,ino,size,mtime_s,mtime_ns,ctime_s,ctime_ns)
             SELECT ?1,?2,path,dev,ino,size,mtime_s,mtime_ns,ctime_s,ctime_ns FROM enqueue_intent",
            params![job.id, node],
        )?;
    }
    tx.execute("DELETE FROM enqueue_intent", [])?;
    tx.commit()?;
    Ok(())
}

fn recover_enqueue(d: &Daemon, db: &Connection) -> Result<()> {
    let after: Option<u64> = db
        .query_row("SELECT after_job FROM enqueue_intent", [], |r| r.get(0))
        .optional()?;
    let Some(after) = after else { return Ok(()) };
    // The daemon serializes all Core queue mutations with this intent. It cannot
    // describe more than one new row; a Core dedup hit never creates a row.
    let jobs = d.state.vault.transfer_list(0, 2)?;
    let mut created = jobs.iter().filter(|j| j.id > after);
    let job = created.next();
    ensure!(
        created.next().is_none(),
        SsyncError::Corrupt("ambiguous upload enqueue intent".into())
    );
    finish_enqueue(db, job)
}

fn find_job(d: &Daemon, id: u64) -> Result<TransferJob> {
    let mut offset = 0;
    loop {
        let page = d.state.vault.transfer_list(offset, 1000)?;
        let count = page.len() as u32;
        if let Some(job) = page.into_iter().find(|job| job.id == id) {
            return Ok(job);
        }
        if count < 1000 {
            return Err(SsyncError::NotFound.into());
        }
        offset += count;
    }
}

/// Every Core job that may still need a source (queued, running or resumable), by id and
/// the node id it was created with. Paged because the daemon never reads Core's tables.
fn live_jobs(d: &Daemon) -> Result<HashMap<u64, Vec<u8>>> {
    let v = &d.state.vault;
    let mut live = HashMap::new();
    let mut offset = 0u32;
    loop {
        let page = v.transfer_list(offset, 1000)?;
        for j in &page {
            if !matches!(j.state, TransferState::Done) {
                live.insert(j.id, explorer::id(&j.node_id)?.to_vec());
            }
        }
        if page.len() < 1000 {
            return Ok(live);
        }
        offset += 1000;
    }
}
fn decode_job(j: TransferJob) -> Value {
    let state = match j.state {
        TransferState::Queued => "queued",
        TransferState::Running => "running",
        TransferState::Done => "done",
        TransferState::Failed => "failed",
        TransferState::Cancelled => "cancelled",
    };
    json!({"id":j.id,"kind":"upload","state":state,"parent_id":j.parent_id,"name":j.name,"size":j.size,"bytes_done":j.bytes_done,"node_id":j.node_id,"error":j.error})
}
pub(crate) fn jobs(d: &Daemon) -> Result<Vec<Value>> {
    let mut all = Vec::new();
    let mut offset = 0u32;
    loop {
        let page = d.state.vault.transfer_list(offset, 1000)?;
        let n = page.len();
        all.extend(page.into_iter().map(decode_job));
        if n < 1000 {
            return Ok(all);
        }
        offset += 1000;
    }
}
pub(crate) fn changed(d: &Daemon) {
    if let Ok(list) = jobs(d) {
        event("durable_transfers_changed", json!({"jobs":list}));
    }
}
pub(super) fn conflict_policy(p: &Value) -> Result<ConflictPolicy> {
    match p
        .get("conflict_policy")
        .and_then(Value::as_str)
        .unwrap_or("keep_both")
    {
        "skip" => Ok(ConflictPolicy::Skip),
        "overwrite" => Ok(ConflictPolicy::Overwrite),
        "keep_both" => Ok(ConflictPolicy::KeepBoth),
        _ => Err(invalid()),
    }
}
fn source_map(d: &Daemon, db: &Connection) -> Result<Sources> {
    let live = live_jobs(d)?;
    let mut stmt = db.prepare(
        "SELECT job,node,path,dev,ino,size,mtime_s,mtime_ns,ctime_s,ctime_ns FROM sources",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, u64>(0)?,
            r.get::<_, Option<Vec<u8>>>(1)?,
            SourceIdentity {
                path: PathBuf::from(r.get::<_, String>(2)?),
                dev: r.get(3)?,
                ino: r.get(4)?,
                size: r.get(5)?,
                mtime_s: r.get(6)?,
                mtime_ns: r.get(7)?,
                ctime_s: r.get(8)?,
                ctime_ns: r.get(9)?,
            },
        ))
    })?;
    let mut entries = HashMap::new();
    let mut stale = HashSet::new();
    for row in rows {
        let (job, node, identity) = row?;
        match node.filter(|n| live.get(&job).is_some_and(|l| l == n)) {
            Some(_) => {
                entries.insert(job, identity);
            }
            // Core row gone (death between the two removes) or a different job instance
            // under a reused number: never serve it, and forget it.
            None => {
                stale.insert(job);
            }
        }
    }
    if !stale.is_empty() {
        let tx = db.unchecked_transaction()?;
        for job in stale {
            tx.execute("DELETE FROM sources WHERE job=?1", [job])?;
        }
        tx.commit()?;
    }
    Ok(Sources {
        private: d.state.dir.clone(),
        entries,
    })
}

/// One `transfer_run_queue` call under a fresh token. Callers own the token's lifetime.
pub(crate) fn run(
    d: &Daemon,
    lane: &DurableLane,
    max: u32,
    cancel: &CancelToken,
) -> Result<(Vec<Value>, u32)> {
    let sources = lane.local(|| {
        d.unlocked()?;
        d.check_upload_admission()?;
        let db = source_db(d)?;
        recover_enqueue(d, &db)?;
        source_map(d, &db)
    })?;
    let progress = Progress(lane);
    let result = match d.state.vault.transfer_run_queue_with_options(
        max,
        &sources,
        &progress,
        cancel,
        TransferRunOptions {
            upload_busy: UploadBusyPolicy::Defer,
        },
    ) {
        // Core owns the queued row and acknowledged-byte journal. Return the
        // typed deferral unchanged: no resume, re-enqueue, sleep, or token cancel.
        Err(SsyncError::UploadBusy { retry_after }) => {
            Err(SsyncError::UploadBusy { retry_after }.into())
        }
        result => result.map_err(anyhow::Error::from),
    };
    // Observe before lifecycle retirement can discard this worker's reply.
    d.upload_cooldown.observe(&result);
    let done = result?;
    lane.local(|| jobs(d).map(|jobs| (jobs, done)))
}

/// Session-local Core settings (policy, network class, rate limits) do not survive lock.
/// The helper remembers the last values it was given and reapplies them after every
/// unlock, before any worker starts; the app reapplies its saved settings on top.
pub(crate) fn reapply(d: &Daemon) -> Result<()> {
    let v = &d.state.vault;
    if let Some(policy) = &*d.policy.lock().unwrap() {
        v.set_transfer_policy(policy.clone())?;
    }
    v.set_network_class(*d.network.lock().unwrap())?;
    let (up, down) = d.limits.get();
    Ok(v.set_transfer_limits(up, down)?)
}

pub(crate) fn parse_max(p: &Value) -> Result<u32> {
    match p.get("max_jobs") {
        None => Ok(4),
        Some(value) => match value.as_u64() {
            Some(n @ 1..=1000) => Ok(n as u32),
            _ => Err(invalid()),
        },
    }
}
pub(crate) fn job_id(p: &Value) -> Result<u64> {
    p.get("job_id").and_then(Value::as_u64).ok_or_else(invalid)
}

/// Administrative and setting calls. Queue-row operations (`transfer_cancel`,
/// `transfer_resume`, `transfer_remove`) need Core's transfer lane and therefore run on
/// the durable lane thread, serialized with the driver; the rest are brief and stay on
/// the FIFO worker so a stalled blob PUT never delays them.
pub(crate) fn call(d: &Daemon, method: &str, p: &Value) -> Result<Value> {
    let v = &d.state.vault;
    match method {
        "transfer_enqueue" => {
            d.unlocked()?;
            let path = local_path(
                p.get("local_path")
                    .and_then(Value::as_str)
                    .ok_or_else(invalid)?,
            )?;
            let identity = SourceIdentity::from_path(&path, &d.state.dir)?;
            let parent = p
                .get("parent_id")
                .and_then(Value::as_str)
                .ok_or_else(invalid)?;
            let name = p.get("name").and_then(Value::as_str).ok_or_else(invalid)?;
            let mime = p.get("mime").and_then(Value::as_str).unwrap_or("");
            // Authenticate the association store before Core queues anything: a store this
            // vault cannot open must never leave an unbound job behind.
            let policy = conflict_policy(p)?;
            let db = source_db(d)?;
            recover_enqueue(d, &db)?;
            let after = v.transfer_list(0, 1)?.first().map_or(0, |j| j.id);
            db.execute(
                "INSERT INTO enqueue_intent VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
                params![
                    after,
                    identity.path.to_string_lossy(),
                    identity.dev,
                    identity.ino,
                    identity.size,
                    identity.mtime_s,
                    identity.mtime_ns,
                    identity.ctime_s,
                    identity.ctime_ns
                ],
            )?;
            let mtime_ms = identity
                .mtime_s
                .saturating_mul(1000)
                .saturating_add(identity.mtime_ns / 1_000_000);
            let (effective_mime, width, height, duration_ms, thumb) = d.durable_preview(
                mime,
                name,
                &identity.path,
                || identity.open(&d.state.dir).ok(),
                |file| identity.validate(file).is_ok(),
            );
            let id = match v.transfer_enqueue(ssync_core::UploadRequest {
                parent_id: parent.to_owned(),
                name: name.to_owned(),
                mime: effective_mime.to_owned(),
                size: identity.size,
                mtime_ms,
                taken_at_ms: 0,
                width,
                height,
                duration_ms,
                thumb,
                conflict_policy: policy,
            }) {
                Ok(id) => id,
                Err(e) => {
                    recover_enqueue(d, &db)?;
                    return Err(e.into());
                }
            };
            let job = find_job(d, id)?;
            if id > after {
                finish_enqueue(&db, Some(&job))?;
            } else {
                // Core deduplicates by public job metadata, not source identity. A
                // second, unrelated path must never replace the first job's source.
                let node = explorer::id(&job.node_id)?;
                let same: bool = db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM sources s JOIN enqueue_intent i
                     USING(path,dev,ino,size,mtime_s,mtime_ns,ctime_s,ctime_ns)
                     WHERE s.job=?1 AND s.node=?2)",
                    params![id, node],
                    |r| r.get(0),
                )?;
                finish_enqueue(&db, None)?;
                ensure!(
                    same,
                    SsyncError::Conflict("an existing upload uses a different source".into())
                );
            }
            changed(d);
            Ok(decode_job(job))
        }
        "transfer_list" => {
            d.unlocked()?;
            let offset = p
                .get("offset")
                .and_then(Value::as_u64)
                .unwrap_or(0)
                .try_into()
                .map_err(|_| invalid())?;
            let limit = p
                .get("limit")
                .and_then(Value::as_u64)
                .unwrap_or(100)
                .try_into()
                .map_err(|_| invalid())?;
            Ok(
                json!({"jobs":v.transfer_list(offset,limit)?.into_iter().map(decode_job).collect::<Vec<_>>()}),
            )
        }
        "transfer_cancel" | "transfer_resume" | "transfer_remove" => {
            d.unlocked()?;
            let id = job_id(p)?;
            match method {
                "transfer_cancel" => v.transfer_cancel(id)?,
                "transfer_resume" => v.transfer_resume(id)?,
                _ => {
                    v.transfer_remove(id)?;
                    // Core's row is authoritative. The association is garbage once that row
                    // is gone; a store that cannot be opened now is pruned at the next run.
                    if let Ok(db) = source_db(d) {
                        let _ = db.execute("DELETE FROM sources WHERE job=?1", [id]);
                    }
                }
            }
            changed(d);
            Ok(json!({"ok":true}))
        }
        "set_active_folder" => {
            d.unlocked()?;
            let f = match p.get("folder_id") {
                None | Some(Value::Null) => None,
                Some(x) => Some(explorer::id(x.as_str().ok_or_else(invalid)?)?),
            };
            v.set_active_folder(f)?;
            Ok(json!({"ok":true}))
        }
        "active_folder" => {
            d.unlocked()?;
            Ok(json!({"folder_id":v.active_folder()?.map(hex::encode)}))
        }
        "set_transfer_policy" => {
            d.unlocked()?;
            let windows = p
                .get("windows")
                .and_then(Value::as_array)
                .ok_or_else(invalid)?
                .iter()
                .map(|w| {
                    Ok(TimeWindow {
                        start_minute: w
                            .get("start_minute")
                            .and_then(Value::as_u64)
                            .ok_or_else(invalid)?
                            .try_into()
                            .map_err(|_| invalid())?,
                        end_minute: w
                            .get("end_minute")
                            .and_then(Value::as_u64)
                            .ok_or_else(invalid)?
                            .try_into()
                            .map_err(|_| invalid())?,
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            let policy = TransferPolicy {
                paused: p
                    .get("paused")
                    .and_then(Value::as_bool)
                    .ok_or_else(invalid)?,
                wifi_lan_only: p
                    .get("wifi_lan_only")
                    .and_then(Value::as_bool)
                    .ok_or_else(invalid)?,
                windows,
            };
            v.set_transfer_policy(policy.clone())?;
            *d.policy.lock().unwrap() = Some(policy);
            changed(d);
            Ok(json!({"ok":true}))
        }
        "set_network_class" => {
            d.unlocked()?;
            let class = match p
                .get("network")
                .and_then(Value::as_str)
                .ok_or_else(invalid)?
            {
                "unknown" => NetworkClass::Unknown,
                "offline" => NetworkClass::Offline,
                "wifi" => NetworkClass::Wifi,
                "lan" => NetworkClass::Lan,
                "cellular" => NetworkClass::Cellular,
                _ => return Err(invalid()),
            };
            v.set_network_class(class)?;
            *d.network.lock().unwrap() = class;
            changed(d);
            Ok(json!({"ok":true}))
        }
        "transfer_policy_block" => {
            d.unlocked()?;
            let block = v.transfer_policy_block()?.map(|b| match b {
                PolicyBlock::Paused => "paused",
                PolicyBlock::Network => "network",
                PolicyBlock::Schedule => "schedule",
            });
            Ok(json!({"block":block}))
        }
        _ => Err(invalid()),
    }
}

/// Serializes the driver with the administrative ops that need Core's transfer lane,
/// on a thread of its own. `lock`/`shutdown`/EOF retire the live run through
/// [`DurableLane::retire`] and never wait for it; a control op interrupts the live run
/// through [`DurableLane::interrupt_for_control`], settles once the lane is free, and the
/// interrupted run is then resumed so the remaining jobs keep their journals.
#[derive(Clone, Default)]
pub struct DurableLane(Arc<Mutex<LaneState>>);
#[derive(Default)]
struct LaneState {
    /// Token of the live driver, installed before `transfer_run_queue` is called.
    run: Option<Arc<CancelToken>>,
    pending: usize,
    retired: bool,
    /// A run request is active (draining, or parked behind a control op).
    active: bool,
    /// The one response owned by this lane's active run, if it has not been settled.
    reply_id: Option<u64>,
    replied: bool,
    /// The run request interrupted for a control op, re-driven once that op settles.
    parked: Option<Parked>,
}
/// What the lane needs to answer a re-driven run request as if it never stopped.
pub(crate) struct Parked {
    pub(crate) reply_id: u64,
    pub(crate) max: u32,
    /// Completed job identities observed at start and after interrupted driver passes.
    pub(crate) seen_done: HashSet<u64>,
    /// Completed jobs accumulated across successful and interrupted driver passes.
    pub(crate) done: u32,
}
impl DurableLane {
    /// Marks the start of a run and installs its token. Every later retirement or
    /// control interruption reaches the driver through it.
    pub fn begin(&self) -> Arc<CancelToken> {
        let mut s = self.0.lock().unwrap();
        let token = Arc::new(CancelToken::new());
        if s.pending != 0 || s.retired {
            token.cancel();
        }
        s.run = Some(token.clone());
        token
    }
    /// Marks the end of a run. `true` when a control op interrupted it and the lane
    /// thread must re-drive the request after that op settles.
    pub fn end(&self, token: &Arc<CancelToken>) -> bool {
        let mut s = self.0.lock().unwrap();
        if s.run.as_ref().is_some_and(|r| Arc::ptr_eq(r, token)) {
            s.run = None;
        }
        !s.retired && s.pending != 0 && token.is_cancelled()
    }
    #[cfg(test)]
    pub fn leave(&self) {
        let mut s = self.0.lock().unwrap();
        s.active = false;
        s.reply_id = None;
    }
    /// Run `finish` while fenced against retirement, and claim the response exactly once.
    /// The closure is deliberately short: it emits the terminal event/reply, never network IO.
    pub fn finish(&self, id: u64, finish: impl FnOnce() -> Result<()>) -> Result<()> {
        let mut s = self.0.lock().unwrap();
        if s.retired || s.replied || s.reply_id != Some(id) {
            return Ok(());
        }
        s.replied = true;
        s.active = false;
        s.reply_id = None;
        finish()
    }
    pub fn is_retired(&self) -> bool {
        self.0.lock().unwrap().retired
    }
    pub fn reserve(&self, id: u64) -> Result<()> {
        let mut s = self.0.lock().unwrap();
        ensure!(!s.retired, SsyncError::Cancelled);
        if s.active {
            return Err(busy());
        }
        s.active = true;
        s.reply_id = Some(id);
        s.replied = false;
        Ok(())
    }
    pub fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
    /// Fence short host-store operations against reset. Never hold this across network I/O.
    pub fn local<T>(&self, f: impl FnOnce() -> Result<T>) -> Result<T> {
        let s = self.0.lock().unwrap();
        ensure!(!s.retired, SsyncError::Cancelled);
        f()
    }
    /// A control op (cancel/resume/remove) is queued behind the live or not-yet-started
    /// run. Called before enqueueing, like `register_transfer` for uploads.
    pub fn interrupt_for_control(&self) -> Result<()> {
        let mut s = self.0.lock().unwrap();
        ensure!(!s.retired, SsyncError::Cancelled);
        if s.pending >= 32 {
            return Err(busy());
        }
        s.pending += 1;
        if let Some(run) = &s.run {
            run.cancel();
        }
        Ok(())
    }
    /// The control op has settled its row: a run queued after it starts normally.
    pub fn settled(&self) {
        let mut s = self.0.lock().unwrap();
        s.pending = s.pending.saturating_sub(1);
    }
    pub fn park(&self, reply_id: u64, max: u32, seen_done: HashSet<u64>, done: u32) -> bool {
        let mut s = self.0.lock().unwrap();
        if s.retired || s.replied || s.reply_id != Some(reply_id) {
            return false;
        }
        s.parked = Some(Parked {
            reply_id,
            max,
            seen_done,
            done,
        });
        true
    }
    pub fn take_parked(&self) -> Option<Parked> {
        let mut s = self.0.lock().unwrap();
        if s.pending == 0 || s.retired {
            s.parked.take()
        } else {
            None
        }
    }
    /// Lock, shutdown or EOF: the run ends as a failure and is not resumed.
    /// Retire the lane and claim the active run's cancellation response, if any.
    pub fn retire(&self) -> Option<u64> {
        let mut s = self.0.lock().unwrap();
        if let Some(run) = &s.run {
            run.cancel();
        }
        s.retired = true;
        let was_active = s.active;
        s.active = false;
        if s.replied || !was_active {
            return None;
        }
        s.replied = true;
        s.reply_id.take()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_changed_before_a_chunk_read_requires_reselection() {
        let tmp = tempfile::tempdir().unwrap();
        let private = tmp.path().join("state");
        fs::create_dir(&private).unwrap();
        let path = tmp.path().join("source.bin");
        fs::write(&path, b"original bytes").unwrap();
        let identity = SourceIdentity::from_path(&path, &private).unwrap();
        let file = identity.open(&private).unwrap();
        fs::write(&path, b"mutated bytes!").unwrap();

        let err = VerifiedFile { file, identity }.read(0, 4).unwrap_err();
        assert!(
            matches!(err, SsyncError::InvalidArgument(message) if message.contains("reselect it"))
        );
    }
}
