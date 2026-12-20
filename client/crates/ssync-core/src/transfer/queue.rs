//! Durable transfer queue (CLIENT_API §7.1). Jobs and their resumable chunk
//! journal live only in the SQLCipher store under `K_local`, in tables created
//! lazily like `writer_identity`: the v5 store version and its required tables
//! are unchanged. Nothing plaintext is journaled that the catalog does not
//! already hold encrypted at rest: a supplied thumbnail is sealed under the job
//! key at enqueue, and chunk rows keep only a blob id and a plaintext digest.
use super::driver::QueueRun;
use super::*;
use crate::{
    CancelToken, ConflictPolicy, NodeKind, TransferJob, TransferKind, TransferProgress,
    TransferState, UploadRequest, browse, preflight, upload::thumbnail,
};
use rusqlite::{Connection, OptionalExtension, params};
use ssync_format::{self as fmt, FileKey, Hash, Id};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, MutexGuard};

const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS transfer_jobs(
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    kind INTEGER NOT NULL CHECK(kind=1),
    state INTEGER NOT NULL CHECK(state IN (0,1,2,3,4)),
    parent BLOB NOT NULL,
    name TEXT NOT NULL,
    node BLOB NOT NULL,
    size INTEGER NOT NULL,
    mtime INTEGER NOT NULL,
    mime TEXT NOT NULL,
    width INTEGER NOT NULL,
    height INTEGER NOT NULL,
    duration INTEGER NOT NULL,
    taken INTEGER NOT NULL,
    conflict INTEGER NOT NULL,
    key BLOB NOT NULL,
    thumb BLOB,
    thumb_w INTEGER NOT NULL DEFAULT 0,
    thumb_h INTEGER NOT NULL DEFAULT 0,
    bytes_done INTEGER NOT NULL DEFAULT 0,
    error TEXT,
    created INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS transfer_ready ON transfer_jobs(state, created, id);
CREATE INDEX IF NOT EXISTS transfer_enqueue_match ON transfer_jobs(parent,name,size,mtime,conflict)
    WHERE kind=1 AND state IN (0,1);
CREATE TABLE IF NOT EXISTS transfer_chunks(
    job INTEGER NOT NULL,
    idx INTEGER NOT NULL,
    digest BLOB NOT NULL,
    blob BLOB NOT NULL,
    plain_len INTEGER NOT NULL,
    PRIMARY KEY(job, idx)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS transfer_encoding(
    job INTEGER PRIMARY KEY, version INTEGER NOT NULL, chunk_size INTEGER NOT NULL,
    compression INTEGER NOT NULL);
CREATE TRIGGER IF NOT EXISTS delete_transfer_encoding AFTER DELETE ON transfer_jobs BEGIN
    DELETE FROM transfer_encoding WHERE job=old.id;
END;
CREATE TABLE IF NOT EXISTS transfer_attempts(
    job INTEGER NOT NULL,
    rid BLOB NOT NULL,
    node BLOB NOT NULL,
    expected_head INTEGER NOT NULL,
    PRIMARY KEY(job, rid)
) WITHOUT ROWID;
CREATE TRIGGER IF NOT EXISTS delete_transfer_attempts AFTER DELETE ON transfer_jobs BEGIN
    DELETE FROM transfer_attempts WHERE job=old.id;
END;";

const ATTEMPTS_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS transfer_attempts(
    job INTEGER NOT NULL,
    rid BLOB NOT NULL,
    node BLOB NOT NULL,
    expected_head INTEGER NOT NULL,
    PRIMARY KEY(job, rid)
) WITHOUT ROWID;
CREATE TRIGGER IF NOT EXISTS delete_transfer_attempts AFTER DELETE ON transfer_jobs BEGIN
    DELETE FROM transfer_attempts WHERE job=old.id;
END;";

const COLUMNS: &str = "id,parent,name,node,size,mtime,mime,width,height,duration,taken,conflict,thumb,thumb_w,thumb_h";

/// One journaled chunk: plaintext BLAKE3, sealed blob id and plaintext length.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Chunk {
    pub idx: u64,
    pub digest: Hash,
    pub blob: Hash,
    pub plain_len: u64,
}

/// Work metadata. The key is loaded only inside a request-bound store operation.
pub(super) struct Job {
    pub id: u64,
    pub parent: Id,
    pub name: String,
    pub node: Id,
    pub size: u64,
    pub mtime_ms: i64,
    pub mime: String,
    pub width: u32,
    pub height: u32,
    pub duration_ms: u64,
    pub taken_at_ms: i64,
    pub conflict: ConflictPolicy,
    /// Thumbnail ciphertext sealed under `key`, with its pixel size.
    pub thumb: Option<(Vec<u8>, u32, u32)>,
}

fn state_code(s: TransferState) -> i64 {
    match s {
        TransferState::Queued => 0,
        TransferState::Running => 1,
        TransferState::Done => 2,
        TransferState::Failed => 3,
        TransferState::Cancelled => 4,
    }
}
fn state_of(code: i64) -> Result<TransferState> {
    Ok(match code {
        0 => TransferState::Queued,
        1 => TransferState::Running,
        2 => TransferState::Done,
        3 => TransferState::Failed,
        4 => TransferState::Cancelled,
        _ => return Err(index::corrupt("transfer job state")),
    })
}
fn conflict_code(c: ConflictPolicy) -> i64 {
    match c {
        ConflictPolicy::Skip => 0,
        ConflictPolicy::Overwrite => 1,
        ConflictPolicy::KeepBoth => 2,
    }
}
fn conflict_of(code: i64) -> Result<ConflictPolicy> {
    Ok(match code {
        0 => ConflictPolicy::Skip,
        1 => ConflictPolicy::Overwrite,
        2 => ConflictPolicy::KeepBoth,
        _ => return Err(index::corrupt("transfer conflict policy")),
    })
}

impl Job {
    fn from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        let conflict = conflict_of(r.get(11)?).map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(
                11,
                rusqlite::types::Type::Integer,
                Box::new(e),
            )
        })?;
        let thumb: Option<Vec<u8>> = r.get(12)?;
        let (w, h): (u32, u32) = (r.get(13)?, r.get(14)?);
        Ok(Self {
            id: r.get(0)?,
            parent: r.get(1)?,
            name: r.get(2)?,
            node: r.get(3)?,
            size: r.get(4)?,
            mtime_ms: r.get(5)?,
            mime: r.get(6)?,
            width: r.get(7)?,
            height: r.get(8)?,
            duration_ms: r.get(9)?,
            taken_at_ms: r.get(10)?,
            conflict,
            thumb: thumb.map(|sealed| (sealed, w, h)),
        })
    }
}

const PUBLIC_COLUMNS: &str = "id,state,parent,name,node,size,bytes_done,error";

fn public_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<TransferJob> {
    let state = state_of(r.get(1)?).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(1, rusqlite::types::Type::Integer, Box::new(e))
    })?;
    Ok(TransferJob {
        id: r.get(0)?,
        kind: TransferKind::Upload,
        state,
        parent_id: hex::encode(r.get::<_, Id>(2)?),
        name: r.get(3)?,
        node_id: hex::encode(r.get::<_, Id>(4)?),
        size: r.get(5)?,
        bytes_done: r.get(6)?,
        error: r.get(7)?,
    })
}

pub(super) fn exists(db: &Connection) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='transfer_jobs')",
        [],
        |r| r.get(0),
    )?)
}
fn attempts_exist(db: &Connection) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='transfer_attempts')",
        [],
        |r| r.get(0),
    )?)
}

/// Outcome of reconciling a job's persisted publish-attempt witnesses against
/// the authenticated `seen` history and current synced `cursor`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AttemptResolution {
    /// No persisted attempt landed, and none is ambiguous; planning may proceed.
    None,
    /// An earlier persisted attempt is present in authenticated `seen` history.
    Committed(Id),
    /// Acceptance of an earlier attempt cannot be resolved from authenticated
    /// history (e.g., cursor advanced past `expected_head + 1` without a `seen`
    /// entry at `expected_head + 1`, or cursor is behind `expected_head`).
    Ambiguous,
}

/// Persists job-to-attempt witnesses inside the seal transaction before
/// `append_log` is sent.
pub(crate) fn record_attempts(
    db: &Connection,
    rid: Id,
    expected_head: u64,
    emitted: &[(u64, Id)],
) -> Result<()> {
    if emitted.is_empty() {
        return Ok(());
    }
    let expected_head = i64::try_from(expected_head)
        .map_err(|_| SsyncError::Protocol("log head exceeds sqlite range".into()))?;
    db.execute_batch(ATTEMPTS_SCHEMA)?;
    let mut stmt = db.prepare_cached(
        "INSERT OR REPLACE INTO transfer_attempts(job,rid,node,expected_head) VALUES(?1,?2,?3,?4)",
    )?;
    for (job, node) in emitted {
        stmt.execute(params![job, rid, node, expected_head])?;
    }
    Ok(())
}

pub(super) fn has_attempts(db: &Connection, ids: &[u64]) -> Result<bool> {
    if ids.is_empty() || !attempts_exist(db)? {
        return Ok(false);
    }
    let mut stmt =
        db.prepare_cached("SELECT EXISTS(SELECT 1 FROM transfer_attempts WHERE job=?1)")?;
    for id in ids {
        if stmt.query_row([id], |r| r.get::<_, bool>(0))? {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(crate) fn resolve_attempts(db: &Connection, job: u64) -> Result<AttemptResolution> {
    if !attempts_exist(db)? {
        return Ok(AttemptResolution::None);
    }
    let mut stmt =
        db.prepare_cached("SELECT rid,node,expected_head FROM transfer_attempts WHERE job=?1")?;
    let witnesses: Vec<(Id, Id, i64)> = stmt
        .query_map([job], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    if witnesses.is_empty() {
        return Ok(AttemptResolution::None);
    }
    let mut seen_rid = db.prepare_cached("SELECT EXISTS(SELECT 1 FROM seen WHERE rid=?1)")?;
    for (rid, node, _) in &witnesses {
        if seen_rid.query_row([rid], |r| r.get::<_, bool>(0))? {
            return Ok(AttemptResolution::Committed(*node));
        }
    }
    let cursor_raw: i64 = db.query_row("SELECT cursor FROM config", [], |r| r.get(0))?;
    let Ok(cursor) = u64::try_from(cursor_raw) else {
        return Ok(AttemptResolution::Ambiguous);
    };
    let mut seen_seq = db.prepare_cached("SELECT EXISTS(SELECT 1 FROM seen WHERE seq=?1)")?;
    for (_, _, expected_raw) in &witnesses {
        let Ok(expected_head) = u64::try_from(*expected_raw) else {
            return Ok(AttemptResolution::Ambiguous);
        };
        if cursor < expected_head {
            return Ok(AttemptResolution::Ambiguous);
        }
        if cursor > expected_head {
            let Some(next_seq) = expected_head
                .checked_add(1)
                .and_then(|s| i64::try_from(s).ok())
            else {
                return Ok(AttemptResolution::Ambiguous);
            };
            if !seen_seq.query_row([next_seq], |r| r.get::<_, bool>(0))? {
                return Ok(AttemptResolution::Ambiguous);
            }
        }
    }
    Ok(AttemptResolution::None)
}
pub(super) fn get(db: &Connection, id: u64) -> Result<Option<TransferJob>> {
    if !exists(db)? {
        return Ok(None);
    }
    let Ok(id) = i64::try_from(id) else {
        return Ok(None);
    };
    let sql = format!("SELECT {PUBLIC_COLUMNS} FROM transfer_jobs WHERE id=?1");
    Ok(db
        .prepare_cached(&sql)?
        .query_row([id], public_row)
        .optional()?)
}
pub(super) fn list(
    db: &Connection,
    offset: u32,
    limit: u32,
    stop: &AtomicBool,
) -> Result<Vec<TransferJob>> {
    if limit == 0 || !exists(db)? {
        return Ok(Vec::new());
    }
    let sql =
        format!("SELECT {PUBLIC_COLUMNS} FROM transfer_jobs ORDER BY id DESC LIMIT ?1 OFFSET ?2");
    let mut stmt = db.prepare_cached(&sql)?;
    let rows = stmt.query_map(params![limit, offset], public_row)?;
    let mut out = Vec::new();
    for row in rows {
        work::check(stop)?;
        out.push(row?);
    }
    Ok(out)
}
/// Ready work (`Queued`, plus `Running` left by an interrupted process), Tier 0
/// first: jobs whose destination is the active folder or inside its subtree.
/// FIFO by creation within a tier. `only` restricts the selection to one job;
/// `eligible` filters before `LIMIT`, and an empty set selects nothing.
pub(super) fn ready(
    db: &Connection,
    folder: Option<Id>,
    only: Option<u64>,
    eligible: Option<&[u64]>,
    max: usize,
    stop: &AtomicBool,
) -> Result<Vec<Job>> {
    if max == 0 || eligible.is_some_and(<[u64]>::is_empty) || !exists(db)? {
        return Ok(Vec::new());
    }
    let scope = in_scope(eligible, 4);
    let sql = format!(
        "WITH RECURSIVE tree(id) AS (
            SELECT ?1
            UNION SELECT n.id FROM nodes n JOIN tree t ON n.parent=t.id WHERE n.visible=1 AND n.kind=1
        )
        SELECT {COLUMNS} FROM transfer_jobs j
        WHERE state IN (0,1) AND (?2 IS NULL OR id=?2){scope}
        ORDER BY (j.parent IN (SELECT id FROM tree)) DESC, j.created, j.id LIMIT ?3"
    );
    let mut stmt = db.prepare_cached(&sql)?;
    let max = max as u32;
    let mut args: Vec<&dyn rusqlite::ToSql> = vec![&folder, &only, &max];
    args.extend(
        eligible
            .unwrap_or_default()
            .iter()
            .map(|i| i as &dyn rusqlite::ToSql),
    );
    let rows = stmt.query_map(&*args, Job::from_row)?;
    let mut out = Vec::new();
    for row in rows {
        work::check(stop)?;
        out.push(row?);
    }
    Ok(out)
}
pub(crate) fn file_key(db: &Connection, id: u64) -> Result<FileKey> {
    let key = Zeroizing::new(
        db.prepare_cached("SELECT key FROM transfer_jobs WHERE id=?1")?
            .query_row([id], |r| r.get::<_, [u8; 32]>(0))?,
    );
    Ok(FileKey::from_bytes(&key))
}

pub(super) fn journal(db: &Connection, job: u64) -> Result<Vec<Chunk>> {
    if !exists(db)? {
        return Ok(Vec::new());
    }
    let mut stmt = db.prepare_cached(
        "SELECT idx,digest,blob,plain_len FROM transfer_chunks WHERE job=?1 ORDER BY idx",
    )?;
    let rows = stmt.query_map([job], |r| {
        Ok(Chunk {
            idx: r.get(0)?,
            digest: r.get(1)?,
            blob: r.get(2)?,
            plain_len: r.get(3)?,
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}
/// Durably records finished chunks and refreshes the byte progress from the journal.
pub(super) fn record(db: &mut Connection, job: u64, chunks: &[Chunk]) -> Result<()> {
    let owned: Vec<(u64, Chunk)> = chunks.iter().map(|c| (job, *c)).collect();
    record_many(db, &owned)
}
/// One transaction for chunks of several jobs (the batch lane).
pub(super) fn record_many(db: &mut Connection, chunks: &[(u64, Chunk)]) -> Result<()> {
    let tx = db.transaction()?;
    let mut jobs = Vec::new();
    for (job, c) in chunks {
        tx.prepare_cached(
            "INSERT OR REPLACE INTO transfer_chunks(job,idx,digest,blob,plain_len) VALUES(?1,?2,?3,?4,?5)",
        )?
        .execute(params![job, c.idx, c.digest, c.blob, c.plain_len])?;
        if jobs.last() != Some(job) {
            jobs.push(*job);
        }
    }
    for job in jobs {
        tx.prepare_cached(
            "UPDATE transfer_jobs SET bytes_done=(SELECT coalesce(sum(plain_len),0) FROM transfer_chunks WHERE job=?1) WHERE id=?1",
        )?
        .execute([job])?;
    }
    tx.commit()?;
    Ok(())
}
/// A generated preview is sealed once; on resume its blob is simply PUT again
/// (same bytes, same id) rather than decoded a second time.
pub(super) fn set_thumb(
    db: &Connection,
    job: u64,
    sealed: &[u8],
    width: u32,
    height: u32,
) -> Result<()> {
    db.prepare_cached("UPDATE transfer_jobs SET thumb=?2, thumb_w=?3, thumb_h=?4 WHERE id=?1")?
        .execute(params![job, sealed, width, height])?;
    Ok(())
}
/// End of a group, in one transaction: published jobs drop key, journal and
/// attempt witnesses and keep their node; failed and requeued jobs retain
/// their journal and witnesses for safe recovery.
pub(super) fn settle(
    db: &mut Connection,
    done: &[(u64, Id)],
    failed: &[(u64, String)],
    eligible: Option<&[u64]>,
) -> Result<()> {
    settle_inner(db, done, failed, Some(eligible))
}

/// Settles already-resolved jobs without resetting other `Running` rows in the
/// active group.
pub(super) fn settle_resolved(
    db: &mut Connection,
    done: &[(u64, Id)],
    failed: &[(u64, String)],
) -> Result<()> {
    settle_inner(db, done, failed, None)
}

fn settle_inner(
    db: &mut Connection,
    done: &[(u64, Id)],
    failed: &[(u64, String)],
    requeue_rest: Option<Option<&[u64]>>,
) -> Result<()> {
    let has_attempts_table = attempts_exist(db)?;
    let tx = db.transaction()?;
    for (id, node) in done {
        tx.prepare_cached("DELETE FROM transfer_chunks WHERE job=?1")?
            .execute([id])?;
        if has_attempts_table {
            tx.prepare_cached("DELETE FROM transfer_attempts WHERE job=?1")?
                .execute([id])?;
        }
        tx.prepare_cached(
            "UPDATE transfer_jobs SET state=2, error=NULL, key=x'', thumb=NULL, thumb_w=0, thumb_h=0, bytes_done=size, node=?2 WHERE id=?1",
        )?
        .execute(params![id, node])?;
    }
    for (id, error) in failed {
        tx.prepare_cached("UPDATE transfer_jobs SET state=3, error=?2 WHERE id=?1")?
            .execute(params![id, error])?;
    }
    if let Some(eligible) = requeue_rest {
        requeue(&tx, eligible)?;
    }
    tx.commit()?;
    Ok(())
}
/// After an interrupted call every job still marked `Running` is work in
/// progress; a scoped run only requeues its `eligible` jobs.
pub(super) fn requeue_running(db: &mut Connection, eligible: Option<&[u64]>) -> Result<usize> {
    if !exists(db)? {
        return Ok(0);
    }
    requeue(db, eligible)
}
fn requeue(db: &Connection, eligible: Option<&[u64]>) -> Result<usize> {
    let sql = format!(
        "UPDATE transfer_jobs SET state=0, error=NULL WHERE state=1{}",
        in_scope(eligible, 1)
    );
    Ok(db
        .prepare_cached(&sql)?
        .execute(rusqlite::params_from_iter(eligible.unwrap_or_default()))?)
}
/// ` AND id IN (?first, ..)` restricting a statement to a scoped run's ids.
fn in_scope(eligible: Option<&[u64]>, first: usize) -> String {
    eligible.map_or(String::new(), |ids| {
        let marks: Vec<String> = (0..ids.len()).map(|i| format!("?{}", i + first)).collect();
        format!(" AND id IN ({})", marks.join(","))
    })
}
/// A source that no longer matches its journal restarts under a fresh key.
pub(super) fn restart(db: &mut Connection, job: u64) -> Result<()> {
    let key = FileKey::generate()?;
    let tx = db.transaction()?;
    tx.prepare_cached("DELETE FROM transfer_chunks WHERE job=?1")?
        .execute([job])?;
    tx.prepare_cached(
        "UPDATE transfer_jobs SET bytes_done=0, key=?2, thumb=NULL, thumb_w=0, thumb_h=0 WHERE id=?1",
    )?
    .execute(params![job, key.as_bytes()])?;
    tx.commit()?;
    Ok(())
}
pub(super) fn set_state(
    db: &mut Connection,
    ids: &[u64],
    state: TransferState,
    error: Option<&str>,
) -> Result<()> {
    let tx = db.transaction()?;
    for id in ids {
        tx.prepare_cached("UPDATE transfer_jobs SET state=?2, error=?3 WHERE id=?1")?
            .execute(params![id, state_code(state), error])?;
    }
    tx.commit()?;
    Ok(())
}
/// Forgets a job row and its journal.
pub(super) fn remove(db: &mut Connection, id: u64) -> Result<bool> {
    if !exists(db)? {
        return Ok(false);
    }
    let Ok(id) = i64::try_from(id) else {
        return Ok(false);
    };
    let has_attempts_table = attempts_exist(db)?;
    let tx = db.transaction()?;
    tx.prepare_cached("DELETE FROM transfer_chunks WHERE job=?1")?
        .execute([id])?;
    if has_attempts_table {
        tx.prepare_cached("DELETE FROM transfer_attempts WHERE job=?1")?
            .execute([id])?;
    }
    let removed = tx
        .prepare_cached("DELETE FROM transfer_jobs WHERE id=?1")?
        .execute([id])?;
    tx.commit()?;
    Ok(removed > 0)
}

/// Legacy jobs without an encoding row must remain v1 on resume.
pub(super) fn encoding(db: &Connection, job: u64) -> Result<(u32, u32, bool)> {
    let exists: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='transfer_encoding')",
        [],
        |r| r.get(0),
    )?;
    if !exists {
        return Ok((0, CHUNK, false));
    }
    Ok(db
        .query_row(
            "SELECT version,chunk_size,compression FROM transfer_encoding WHERE job=?",
            [job],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?
        .unwrap_or((0, CHUNK, false)))
}

/// Serves one job from a borrowed source.
pub(super) struct Borrowed<'a>(pub u64, pub &'a dyn ByteSource);
impl TransferSources for Borrowed<'_> {
    fn open<'s>(&'s self, job: u64) -> Result<Box<dyn ByteSource + 's>> {
        if job != self.0 {
            return Err(SsyncError::NotFound);
        }
        Ok(Box::new(RefSource(self.1)))
    }
}
struct RefSource<'a>(&'a dyn ByteSource);
impl ByteSource for RefSource<'_> {
    fn len(&self) -> Result<u64> {
        self.0.len()
    }
    fn read(&self, offset: u64, len: u32) -> Result<Vec<u8>> {
        self.0.read(offset, len)
    }
}
impl TransferSources for Fixed {
    fn open<'s>(&'s self, _job: u64) -> Result<Box<dyn ByteSource + 's>> {
        Ok(Box::new(self.clone()))
    }
}

impl Vault {
    /// Queues one upload durably. Validation mirrors `upload_stream`; an
    /// identical queued job returns its existing id instead of a duplicate.
    pub fn transfer_enqueue(&self, req: UploadRequest) -> Result<u64> {
        let request = self.unlocked()?.request()?;
        let name = preflight::normalize(&req.name)?;
        let options = self.upload_writer_options(&request)?;
        let cdc_pref = self.upload_cdc_enabled(&request)?;
        let (chunk_size, _) =
            self.upload_geometry(&request, req.size, || self.admit_transfer(&request))?;
        let version: u32 = if options.delta
            && cdc_pref
            && req.size >= fmt::delta::MIN_DELTA_FILE_SIZE
        {
            3
        } else {
            2
        };
        let parent = browse::parse(&req.parent_id)?;
        preflight::check_not_reserved(parent, &name)?;
        self.work(
            &request,
            |_| Ok(()),
            |disk, (), stop| {
                work::check(stop)?;
                disk.db.execute_batch(SCHEMA)?;
                let tx = disk.db.transaction()?;
                browse::require(&tx, &parent, NodeKind::Dir)?;
                let existing: Option<u64> = tx
                    .prepare_cached(
                        "SELECT id FROM transfer_jobs WHERE kind=1 AND state IN (0,1) AND parent=?1 AND name=?2
                         AND size=?3 AND mtime=?4 AND conflict=?5 ORDER BY id LIMIT 1",
                    )?
                    .query_row(
                        params![parent, name, req.size, req.mtime_ms, conflict_code(req.conflict_policy)],
                        |r| r.get::<_, u64>(0),
                    )
                    .optional()?;
                if let Some(id) = existing {
                    return Ok(id);
                }
                let node = fmt::random_id()?;
                let key = FileKey::generate()?;
                // A supplied preview is re-encoded to the bounded baseline JPEG and
                // sealed now: its plaintext is never written to the store.
                let thumb = match req.thumb.as_deref().and_then(thumbnail) {
                    Some((jpeg, width, height)) => {
                        let sealed = Zeroizing::new(fmt::seal_thumb(&key, &jpeg)?);
                        Some((sealed.to_vec(), width, height))
                    }
                    None => None,
                };
                tx.prepare_cached(
                    "INSERT INTO transfer_jobs(kind,state,parent,name,node,size,mtime,mime,width,height,duration,taken,conflict,key,thumb,thumb_w,thumb_h,bytes_done,error,created)
                     VALUES(1,0,?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,0,NULL,?16)",
                )?
                .execute(params![
                    parent,
                    name,
                    node,
                    req.size,
                    req.mtime_ms,
                    req.mime,
                    req.width,
                    req.height,
                    req.duration_ms,
                    req.taken_at_ms,
                    conflict_code(req.conflict_policy),
                    key.as_bytes(),
                    thumb.as_ref().map(|t| t.0.as_slice()),
                    thumb.as_ref().map_or(0, |t| t.1),
                    thumb.as_ref().map_or(0, |t| t.2),
                    now_ms()
                ])?;
                let id = u64::try_from(tx.last_insert_rowid())
                    .map_err(|_| index::corrupt("transfer job id"))?;
                tx.execute("INSERT INTO transfer_encoding VALUES(?,?,?,?)",
                    params![id, version, chunk_size, options.compression])?;
                tx.commit()?;
                Ok(id)
            },
            |_, id| Ok(id),
        )
    }

    /// Newest first. Terminal rows stay until `transfer_remove`.
    pub fn transfer_list(&self, offset: u32, limit: u32) -> Result<Vec<TransferJob>> {
        if limit > 1000 {
            return Err(SsyncError::InvalidArgument(
                "transfer page exceeds 1000".into(),
            ));
        }
        self.query(|db, stop| list(db, offset, limit, stop))
    }

    /// Stops queued or failed work. Finished chunks stay journaled so a later
    /// `transfer_resume` does not upload them again. Done jobs are unaffected.
    pub fn transfer_cancel(&self, id: u64) -> Result<()> {
        let request = self.unlocked()?.request()?;
        let lane = self.resume(&request)?.transfer_lane.clone();
        let _admin = try_lane(&lane)?;
        self.work(
            &request,
            |_| Ok(()),
            |disk, (), stop| {
                work::check(stop)?;
                let job = get(&disk.db, id)?.ok_or(SsyncError::NotFound)?;
                match job.state {
                    TransferState::Queued | TransferState::Running | TransferState::Failed => {
                        set_state(&mut disk.db, &[id], TransferState::Cancelled, None)
                    }
                    TransferState::Done | TransferState::Cancelled => Ok(()),
                }
            },
            |_, ()| Ok(()),
        )
    }

    /// Re-queues failed or cancelled work.
    pub fn transfer_resume(&self, id: u64) -> Result<()> {
        let request = self.unlocked()?.request()?;
        let lane = self.resume(&request)?.transfer_lane.clone();
        let _admin = try_lane(&lane)?;
        self.work(
            &request,
            |_| Ok(()),
            |disk, (), stop| {
                work::check(stop)?;
                let job = get(&disk.db, id)?.ok_or(SsyncError::NotFound)?;
                match job.state {
                    TransferState::Failed | TransferState::Cancelled => {
                        set_state(&mut disk.db, &[id], TransferState::Queued, None)
                    }
                    TransferState::Queued | TransferState::Running | TransferState::Done => Ok(()),
                }
            },
            |_, ()| Ok(()),
        )
    }

    /// Forgets a job and its journal. Blobs already on the server are left for GC.
    pub fn transfer_remove(&self, id: u64) -> Result<()> {
        let request = self.unlocked()?.request()?;
        let lane = self.resume(&request)?.transfer_lane.clone();
        let _admin = try_lane(&lane)?;
        let removed = self.work(
            &request,
            |_| Ok(()),
            |disk, (), stop| {
                work::check(stop)?;
                remove(&mut disk.db, id)
            },
            |_, removed| Ok(removed),
        )?;
        if removed {
            Ok(())
        } else {
            Err(SsyncError::NotFound)
        }
    }

    /// Runs one queued job to a terminal state. Progress is reported per byte;
    /// the returned job carries the published node or the failure.
    pub fn transfer_run(
        &self,
        id: u64,
        source: &dyn ByteSource,
        progress: &dyn TransferProgress,
        cancel: &CancelToken,
    ) -> Result<TransferJob> {
        self.transfer_run_with_options(id, source, progress, cancel, TransferRunOptions::default())
    }

    /// Runs one job with per-invocation busy handling. `Defer` returns typed
    /// `UploadBusy` without an inline busy retry, leaving unfinished work queued
    /// with acknowledged chunks journaled. In-flight chunks are joined first;
    /// cancellation and session retirement retain their usual precedence.
    pub fn transfer_run_with_options(
        &self,
        id: u64,
        source: &dyn ByteSource,
        progress: &dyn TransferProgress,
        cancel: &CancelToken,
        options: TransferRunOptions,
    ) -> Result<TransferJob> {
        let request = self.unlocked()?.request()?;
        if self.query_for(&request, |db, _| get(db, id))?.is_none() {
            return Err(SsyncError::NotFound);
        }
        self.run_queue(
            &request,
            QueueRun {
                only: Some(id),
                eligible: None,
                max_jobs: 1,
                sources: &Borrowed(id, source),
                progress,
                cancel,
                options,
            },
        )?;
        self.query_for(&request, |db, _| get(db, id))?
            .ok_or(SsyncError::NotFound)
    }

    /// Drains queued work in focus order with bounded parallel workers and
    /// publishes finished files in shared records. Returns the number of jobs
    /// that reached `Done`. Per-job progress is durable in `transfer_list`;
    /// `progress` reports the group's aggregate journaled bytes. A call-level
    /// failure (lock, cancellation, policy, exhausted network retries) leaves
    /// every unfinished job `Queued` with its journal intact; a job-level
    /// failure marks only that job `Failed`.
    pub fn transfer_run_queue(
        &self,
        max_jobs: u32,
        sources: &dyn TransferSources,
        progress: &dyn TransferProgress,
        cancel: &CancelToken,
    ) -> Result<u32> {
        self.transfer_run_queue_with_options(
            max_jobs,
            sources,
            progress,
            cancel,
            TransferRunOptions::default(),
        )
    }

    /// Drains queued work with the same durability and fencing as
    /// `transfer_run_queue`, but lets a scheduling owner defer on the first
    /// typed `UploadBusy`. This does not bypass the shared admission floor or
    /// change retries for any other error. Parallel acknowledgements are
    /// journaled before returning; it does not abort already in-flight chunks.
    pub fn transfer_run_queue_with_options(
        &self,
        max_jobs: u32,
        sources: &dyn TransferSources,
        progress: &dyn TransferProgress,
        cancel: &CancelToken,
        options: TransferRunOptions,
    ) -> Result<u32> {
        if max_jobs == 0 || max_jobs > 1000 {
            return Err(SsyncError::InvalidArgument("jobs must be 1..=1000".into()));
        }
        let request = self.unlocked()?.request()?;
        self.run_queue(
            &request,
            QueueRun {
                only: None,
                eligible: None,
                max_jobs,
                sources,
                progress,
                cancel,
                options,
            },
        )
    }

    /// `transfer_run_queue_with_options` restricted to `eligible` job ids:
    /// excluded jobs are never selected, opened or mutated. Focus reselection
    /// and window-boundary yielding apply within the set; an empty set runs nothing.
    /// `max_jobs` must be within 1..=1000, `eligible` at most 1,000 ids, and every
    /// id at most `i64::MAX`, or the call fails with `InvalidArgument`.
    pub fn transfer_run_queue_eligible(
        &self,
        eligible: &[u64],
        max_jobs: u32,
        sources: &dyn TransferSources,
        progress: &dyn TransferProgress,
        cancel: &CancelToken,
        options: TransferRunOptions,
    ) -> Result<u32> {
        if max_jobs == 0
            || max_jobs > 1000
            || eligible.len() > 1000
            || eligible.iter().any(|&i| i > i64::MAX as u64)
        {
            return Err(SsyncError::InvalidArgument(
                "jobs and eligible ids must be within 1..=1000, 0..=1000, and <= i64::MAX".into(),
            ));
        }
        if eligible.is_empty() {
            return Ok(0);
        }
        let request = self.unlocked()?.request()?;
        self.run_queue(
            &request,
            QueueRun {
                only: None,
                eligible: Some(eligible),
                max_jobs,
                sources,
                progress,
                cancel,
                options,
            },
        )
    }
}

/// Serializes drivers of one session so `Running` is never observed for live work.
pub(super) fn try_lane(lane: &Arc<Mutex<()>>) -> Result<MutexGuard<'_, ()>> {
    lane.try_lock().map_err(|_| {
        SsyncError::Conflict("a transfer driver is already running for this vault".into())
    })
}
fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}
